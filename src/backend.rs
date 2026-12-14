//! The ONLY module allowed to touch sockets or spawn processes (checked by tests/egress.rs).
//! In test mode `Real` is never constructed: `select` returns `Mock`.
use crate::policy::Config;
use crate::stats::Stats;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub trait Backend: Send + Sync {
    fn hosts(&self) -> Vec<String>;
    fn call(
        &self,
        host: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String>;
    /// Stop what this process opened (tunnels). Called when the client goes away.
    fn shutdown(&self) {}
}

#[derive(Clone, Debug)]
pub enum Target {
    Socket(String),
    Ssh {
        target: String,
        remote_socket: String,
    },
}

pub fn default_socket() -> String {
    let base = std::env::var("XDG_CONFIG_HOME")
        .unwrap_or_else(|_| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    format!("{base}/herdr/herdr.sock")
}

/// HERDR_MCP_HOSTS = path to {"hosts":{"name":{"socket":".."} | {"ssh":"user@host","remote_socket":".."}}}
pub fn load_hosts() -> BTreeMap<String, Target> {
    let mut m = BTreeMap::new();
    let parsed = std::env::var("HERDR_MCP_HOSTS")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    if let Some(h) = parsed
        .as_ref()
        .and_then(|v| v.get("hosts"))
        .and_then(|h| h.as_object())
    {
        for (name, c) in h {
            let t = if let Some(s) = c.get("ssh").and_then(|x| x.as_str()) {
                Target::Ssh {
                    target: s.to_string(),
                    remote_socket: c
                        .get("remote_socket")
                        .and_then(|x| x.as_str())
                        .unwrap_or("~/.config/herdr/herdr.sock")
                        .to_string(),
                }
            } else {
                Target::Socket(
                    c.get("socket")
                        .and_then(|x| x.as_str())
                        .map(String::from)
                        .unwrap_or_else(default_socket),
                )
            };
            m.insert(name.clone(), t);
        }
    }
    if m.is_empty() {
        m.insert("local".into(), Target::Socket(default_socket()));
    }
    m
}

/// Optional per-host notes from the same file: description, default_dir, group, aliases.
pub fn load_meta() -> BTreeMap<String, Value> {
    let parsed = std::env::var("HERDR_MCP_HOSTS")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let mut m = BTreeMap::new();
    if let Some(h) = parsed
        .as_ref()
        .and_then(|v| v.get("hosts"))
        .and_then(|h| h.as_object())
    {
        for (name, c) in h {
            let mut o = serde_json::Map::new();
            for k in ["description", "default_dir", "group", "aliases"] {
                if let Some(v) = c.get(k) {
                    o.insert(k.into(), v.clone());
                }
            }
            m.insert(name.clone(), Value::Object(o));
        }
    }
    m
}

pub fn select(cfg: &Config, stats: Arc<Stats>) -> Box<dyn Backend> {
    let hosts = load_hosts();
    if cfg.test_mode {
        Box::new(Mock {
            hosts,
            stats,
            st: Mutex::new(MockState::default()),
        })
    } else {
        Box::new(real::Real::new(hosts))
    }
}

// ---------------------------------------------------------------- real (single egress point)
mod real {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::Instant;

    extern "C" {
        fn prctl(option: i32, ...) -> i32;
        fn getppid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;

    type Spawn = (Command, mpsc::Sender<std::io::Result<Child>>);

    /// PR_SET_PDEATHSIG fires when the THREAD that forked the child exits, not the process:
    /// every tunnel is forked by this one thread, which lives as long as the process.
    fn spawn_tunnel(cmd: Command) -> std::io::Result<Child> {
        static TX: std::sync::OnceLock<mpsc::Sender<Spawn>> = std::sync::OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Spawn>();
            std::thread::spawn(move || {
                for (mut c, back) in rx {
                    let _ = back.send(c.spawn());
                }
            });
            tx
        });
        let (btx, brx) = mpsc::channel();
        tx.send((cmd, btx))
            .map_err(|_| std::io::Error::other("spawner gone"))?;
        brx.recv()
            .map_err(|_| std::io::Error::other("spawner gone"))?
    }

    /// Stop a tunnel and its ProxyCommand: SIGTERM to the whole process group, then SIGKILL.
    fn stop(mut c: Child) {
        let g = -(c.id() as i32);
        unsafe { kill(g, SIGTERM) };
        let t0 = Instant::now();
        while matches!(c.try_wait(), Ok(None)) && t0.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { kill(g, SIGKILL) };
        let _ = c.wait();
    }

    type Slot = Arc<Mutex<Option<Child>>>;

    pub struct Real {
        hosts: BTreeMap<String, Target>,
        tunnels: Mutex<BTreeMap<String, Slot>>,
    }

    /// Wait until the local end of the tunnel accepts connections (or the ssh gave up).
    fn wait_socket(local: &str, child: &mut Child) {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            if UnixStream::connect(local).is_ok() || !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    impl Real {
        pub fn new(hosts: BTreeMap<String, Target>) -> Self {
            Real {
                hosts,
                tunnels: Mutex::new(BTreeMap::new()),
            }
        }

        fn socket_for(&self, host: &str) -> Result<String, String> {
            match self.hosts.get(host).ok_or("unknown_host")? {
                Target::Socket(p) => Ok(p.clone()),
                Target::Ssh {
                    target,
                    remote_socket,
                } => {
                    let tmp = std::env::temp_dir();
                    let local = format!("{}/herdr-mcp-{host}.sock", tmp.display());
                    // one lock per host: other hosts never queue behind this one
                    let slot = self
                        .tunnels
                        .lock()
                        .unwrap()
                        .entry(host.to_string())
                        .or_default()
                        .clone();
                    let mut own = slot.lock().unwrap();
                    if let Some(c) = own.as_mut() {
                        if matches!(c.try_wait(), Ok(None)) {
                            return Ok(local);
                        }
                    }
                    if let Some(old) = own.take() {
                        stop(old);
                    }
                    // One tunnel per host for ALL herdr-mcp processes of this user: reuse a live
                    // one, and decide under a file lock so two servers never open two tunnels.
                    let lock = std::fs::File::create(tmp.join(format!("herdr-mcp-{host}.lock")))
                        .map_err(|e| format!("tunnel_lock: {e}"))?;
                    lock.lock().map_err(|e| format!("tunnel_lock: {e}"))?;
                    if UnixStream::connect(&local).is_ok() {
                        return Ok(local);
                    }
                    let _ = std::fs::remove_file(&local);
                    let parent = std::process::id() as i32;
                    let mut cmd = Command::new("ssh");
                    cmd.args([
                        "-N",
                        "-o",
                        "BatchMode=yes",
                        "-o",
                        "ExitOnForwardFailure=yes",
                        "-o",
                        "ControlPath=none",
                        "-o",
                        "ServerAliveInterval=30",
                        "-o",
                        "StreamLocalBindUnlink=yes",
                        "-L",
                    ])
                    .arg(format!("{local}:{remote_socket}"))
                    .arg(target)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    // own group: ssh and its ProxyCommand are stopped together
                    .process_group(0);
                    // The tunnel dies with this process, even on SIGKILL (no orphan ssh/nc).
                    unsafe {
                        cmd.pre_exec(move || {
                            if prctl(PR_SET_PDEATHSIG, SIGTERM as std::ffi::c_ulong) != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            if getppid() != parent {
                                return Err(std::io::Error::from_raw_os_error(3));
                            }
                            Ok(())
                        });
                    }
                    let mut child =
                        spawn_tunnel(cmd).map_err(|e| format!("ssh_spawn_failed: {e}"))?;
                    wait_socket(&local, &mut child);
                    *own = Some(child);
                    Ok(local)
                }
            }
        }
    }

    impl Backend for Real {
        fn hosts(&self) -> Vec<String> {
            self.hosts.keys().cloned().collect()
        }
        fn shutdown(&self) {
            let slots: Vec<Slot> = self.tunnels.lock().unwrap().values().cloned().collect();
            for s in slots {
                if let Some(c) = s.lock().unwrap().take() {
                    stop(c);
                }
            }
        }
        fn call(
            &self,
            host: &str,
            method: &str,
            params: Value,
            timeout: Duration,
        ) -> Result<Value, String> {
            let path = self.socket_for(host)?;
            let mut s = match UnixStream::connect(&path) {
                Ok(s) => s,
                // a shared tunnel whose owner just went away: open ours, once
                Err(_) => {
                    let path = self.socket_for(host)?;
                    UnixStream::connect(&path)
                        .map_err(|e| format!("herdr_unreachable: {path}: {e}"))?
                }
            };
            let _ = s.set_read_timeout(Some(timeout));
            let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
            let req = json!({"id":"mcp","method":method,"params":params});
            writeln!(s, "{req}").map_err(|e| format!("write_failed: {e}"))?;
            let mut line = String::new();
            BufReader::new(s)
                .read_line(&mut line)
                .map_err(|e| format!("read_failed: {e}"))?;
            let v: Value = serde_json::from_str(&line).map_err(|e| format!("bad_response: {e}"))?;
            if let Some(err) = v.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("herdr error");
                let code = err.get("code").and_then(|c| c.as_str()).unwrap_or("error");
                return Err(format!("{code}: {msg}"));
            }
            Ok(v.get("result").cloned().unwrap_or(Value::Null))
        }
    }
}

// ---------------------------------------------------------------- mock (test mode)
#[derive(Default)]
struct MockState {
    n: u32,
    ws: Vec<(String, String)>,
    text: BTreeMap<String, String>,
}

pub struct Mock {
    hosts: BTreeMap<String, Target>,
    stats: Arc<Stats>,
    st: Mutex<MockState>,
}

impl Backend for Mock {
    fn hosts(&self) -> Vec<String> {
        self.hosts.keys().cloned().collect()
    }
    fn call(&self, host: &str, method: &str, p: Value, _t: Duration) -> Result<Value, String> {
        #[cfg(feature = "mutant")]
        {
            // deliberate leak used by the mutation test: the egress proof MUST fail with this on
            let _ = std::os::unix::net::UnixStream::connect(default_socket());
        }
        if !self.hosts.contains_key(host) {
            return Err("unknown_host".into());
        }
        // Real-looking targets exist in the config: count them as blocked, never touch them.
        self.stats.egress_blocked();
        let mut s = self.st.lock().unwrap();
        let pid = |p: &Value| {
            p.get("pane_id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        Ok(match method {
            "workspace.list" => json!({"type":"workspace_list","workspaces":s.ws.iter()
                .map(|(i,l)| json!({"workspace_id":i,"label":l,"pane_count":1,"agent_status":"unknown"})).collect::<Vec<_>>()}),
            "workspace.create" => {
                s.n += 1;
                let id = format!("w{}", s.n);
                let label = p
                    .get("label")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                s.ws.push((id.clone(), label.clone()));
                json!({"type":"workspace_created","root_pane":{"pane_id":format!("{id}:p1")},
                       "workspace":{"workspace_id":id,"label":label}})
            }
            "pane.list" => {
                let w = p
                    .get("workspace_id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                json!({"type":"pane_list","panes":[{"pane_id":format!("{w}:p1"),"workspace_id":w}]})
            }
            "pane.send_input" | "pane.send_text" | "pane.send_keys" => {
                let text = p.get("text").and_then(|x| x.as_str()).unwrap_or("");
                if let Some(i) = text.find("__HM_") {
                    let id: String = text[i + 5..].chars().take_while(|c| *c != '_').collect();
                    let out = format!("__HM_{id}_S__\n[TEST] simulated output\n__HM_{id}_E_0__\n");
                    s.text.insert(pid(&p), out);
                }
                json!({"type":"ok"})
            }
            "pane.wait_for_output" => {
                let t = s.text.get(&pid(&p)).cloned().unwrap_or_default();
                json!({"type":"pane_output_matched","read":{"pane_id":pid(&p),"text":t}})
            }
            "pane.read" => {
                let t = s.text.get(&pid(&p)).cloned().unwrap_or_default();
                json!({"type":"pane_read","read":{"pane_id":pid(&p),"text":t}})
            }
            "workspace.close" => {
                let w = p.get("workspace_id").and_then(|x| x.as_str()).unwrap_or("");
                s.ws.retain(|(i, _)| i != w);
                json!({"type":"ok"})
            }
            "agent.list" => json!({"type":"agent_list","agents":[]}),
            other => return Err(format!("mock_unsupported: {other}")),
        })
    }
}
