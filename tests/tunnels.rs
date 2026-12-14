//! Real backend, real process tree: ssh tunnels must die with the server and be shared.
//! A fake `ssh` on PATH binds the local forward socket, answers Herdr, and starts a child
//! that plays the ProxyCommand (`nc`), stopped by the fake ssh on SIGTERM/SIGHUP like OpenSSH does.
mod common;
use common::Mcp;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const FAKE_SSH: &str = r#"#!/usr/bin/env python3
import os, sys, socket, signal, subprocess
# single thread, like ssh: with threads, SIGTERM may land on a thread that cannot run the handler
d = os.environ["HM_FAKE_DIR"]
a = sys.argv[1:]
local = a[a.index("-L") + 1].split(":", 1)[0]
nc = subprocess.Popen(["sleep", "300"])
with open(os.path.join(d, "pids"), "a") as f:
    f.write("ssh %d\nnc %d\n" % (os.getpid(), nc.pid))
# reentrant: the parent-death signal can arrive twice (once per exiting thread of the parent)
def bye(*_):
    os.kill(nc.pid, signal.SIGTERM); os._exit(0)
signal.signal(signal.SIGTERM, bye); signal.signal(signal.SIGHUP, bye)
tmp = local + ".t%d" % os.getpid()
s = socket.socket(socket.AF_UNIX); s.bind(tmp); s.listen(64); os.replace(tmp, local)
while True:
    c, _ = s.accept()
    c.settimeout(2)
    try:
        f = c.makefile("rwb")
        if f.readline():
            f.write(b'{"id":"mcp","result":{"type":"workspace_list","workspaces":[]}}\n'); f.flush()
    except OSError:
        pass
    c.close()
"#;

struct Fx {
    dir: PathBuf,
    env: Vec<(String, String)>,
}

fn fixture(name: &str) -> Fx {
    // short path: a Unix socket path is limited to 108 bytes
    let dir = std::env::temp_dir().join(format!("hmt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let ssh = dir.join("bin/ssh");
    std::fs::write(&ssh, FAKE_SSH).unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&ssh)
        .status()
        .unwrap();
    let hosts = dir.join("hosts.json");
    std::fs::write(
        &hosts,
        json!({"hosts":{"r":{"ssh":"user@203.0.113.7","remote_socket":"/srv/herdr/herdr.sock"}}})
            .to_string(),
    )
    .unwrap();
    let d = dir.display().to_string();
    let env = vec![
        (
            "PATH".into(),
            format!("{d}/bin:{}", std::env::var("PATH").unwrap()),
        ),
        ("TMPDIR".into(), d.clone()),
        ("HM_FAKE_DIR".into(), d.clone()),
        ("HERDR_MCP_HOSTS".into(), hosts.display().to_string()),
    ];
    Fx { dir, env }
}

impl Fx {
    fn start(&self) -> Mcp {
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        Mcp::start(&env)
    }
    fn pids(&self, kind: &str) -> Vec<u32> {
        std::fs::read_to_string(self.dir.join("pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix(&format!("{kind} ")))
            .map(|p| p.parse().unwrap())
            .collect()
    }
    /// fake ssh + fake nc still alive, after waiting up to 3 s for them to go
    fn survivors(&self) -> Vec<String> {
        let t0 = Instant::now();
        loop {
            let mut all = self.pids("ssh");
            all.extend(self.pids("nc"));
            all.retain(|p| alive(*p));
            if all.is_empty() || t0.elapsed() > Duration::from_secs(3) {
                return all
                    .into_iter()
                    .map(|p| std::fs::read_to_string(format!("/proc/{p}/stat")).unwrap_or_default())
                    .collect();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        // a failed run must not leave its processes behind
        let mut left = self.pids("ssh");
        left.extend(self.pids("nc"));
        for p in left.into_iter().filter(|p| alive(*p)) {
            let _ = std::process::Command::new("kill")
                .args(["-9", &p.to_string()])
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn alive(pid: u32) -> bool {
    // a zombie is dead: it only waits for its reaper
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            !s.rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z')
        })
        .unwrap_or(false)
}

fn reach(m: &mut Mcp) {
    let (r, err) = m.tool("sessions_list", json!({"host":"r"}));
    assert!(!err && r["sessions"].as_array().unwrap().is_empty(), "{r}");
}

#[test]
fn tunnel_dies_when_the_server_is_killed() {
    let fx = fixture("k");
    let mut m = fx.start();
    reach(&mut m);
    assert_eq!(fx.pids("ssh").len(), 1);
    m.kill9();
    assert_eq!(
        fx.survivors(),
        Vec::<String>::new(),
        "orphan ssh/nc after SIGKILL"
    );
}

#[test]
fn tunnel_dies_when_the_client_goes_away() {
    let fx = fixture("e");
    let mut m = fx.start();
    reach(&mut m);
    m.close_stdin();
    assert_eq!(
        fx.survivors(),
        Vec::<String>::new(),
        "orphan ssh/nc after stdin EOF"
    );
}

#[test]
fn nothing_is_opened_before_the_first_call() {
    let fx = fixture("l");
    let mut m = fx.start();
    let _ = m.tool_names();
    std::thread::sleep(Duration::from_millis(500));
    assert!(fx.pids("ssh").is_empty(), "a tunnel was opened at startup");
    reach(&mut m);
    assert_eq!(fx.pids("ssh").len(), 1);
}

#[test]
fn two_servers_share_one_tunnel_and_survive_its_owner() {
    let fx = fixture("s");
    let mut a = fx.start();
    reach(&mut a);
    let mut b = fx.start();
    reach(&mut b);
    reach(&mut a);
    assert_eq!(
        fx.pids("ssh").len(),
        1,
        "one tunnel per host, not one per server"
    );
    // the owner goes away: the other server opens its own tunnel and keeps working
    a.kill9();
    std::thread::sleep(Duration::from_millis(300));
    reach(&mut b);
    assert_eq!(fx.pids("ssh").len(), 2, "b reopened a tunnel");
    b.close_stdin();
    assert_eq!(fx.survivors(), Vec::<String>::new());
}
