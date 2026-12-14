#!/bin/sh
# Follow the rolling "edge" prerelease: when its COMMIT changes, install the new binary.
#   herdr-mcp-suivre.sh            check once, install if edge moved (run by the timer)
#   herdr-mcp-suivre.sh retour     roll back to the previous binary and pause following
#   herdr-mcp-suivre.sh reprendre  resume following edge
# Atomic: the new binary is written next to the live one, verified (sha256 + --version must
# name the commit), then renamed over it. Running servers keep their own (old) inode and are
# never killed; new sessions exec the new file. The previous binary stays as herdr-mcp.precedent.
set -eu
REPO="${HERDR_REPO:-TojiiSamaa/herdr-mcp-rust}"
ARCH="linux-$(uname -m)"
BIN="${HERDR_BIN:-$HOME/.local/bin/herdr-mcp}"
ETAT="${XDG_STATE_HOME:-$HOME/.local/state}/herdr-mcp"
URL="https://github.com/$REPO/releases/download/edge"
mkdir -p "$ETAT"
log() { echo "$(date -u +%FT%TZ) $*" | tee -a "$ETAT/suivre.log"; }

case "${1:-}" in
retour)
  [ -x "$BIN.precedent" ] || { log "retour: pas de $BIN.precedent"; exit 1; }
  cp -p "$BIN.precedent" "$BIN.nouveau" && mv -f "$BIN.nouveau" "$BIN"
  touch "$ETAT/pause"; rm -f "$ETAT/commit"
  log "retour: $("$BIN" --version </dev/null 2>/dev/null || echo '?') ; suivi en pause ($ETAT/pause)"
  exit 0 ;;
reprendre) rm -f "$ETAT/pause"; log "suivi repris"; exit 0 ;;
esac

[ -e "$ETAT/pause" ] && exit 0
voulu=$(curl -fsSL -m 20 "$URL/COMMIT" 2>/dev/null | tr -dc 0-9a-f) || exit 0
[ ${#voulu} -eq 40 ] || exit 0
[ "$voulu" = "$(cat "$ETAT/commit" 2>/dev/null)" ] && exit 0

tmp="$BIN.nouveau"
trap 'rm -f "$tmp" "$tmp.sums"' EXIT
curl -fsSL -m 120 -o "$tmp" "$URL/herdr-mcp-$ARCH"
curl -fsSL -m 20 -o "$tmp.sums" "$URL/SHA256SUMS"
attendu=$(awk -v f="herdr-mcp-$ARCH" '$2==f {print $1}' "$tmp.sums")
[ "$(sha256sum "$tmp" | cut -d' ' -f1)" = "$attendu" ] || { log "somme sha256 fausse pour $voulu"; exit 1; }
chmod 755 "$tmp"
v=$("$tmp" --version </dev/null) || { log "--version échoue pour $voulu"; exit 1; }
case "$v" in *"($voulu)"*) ;; *) log "binaire « $v » != COMMIT $voulu (release en cours ?)"; exit 0 ;; esac

[ -e "$BIN" ] && ln -f "$BIN" "$BIN.precedent"
mv -f "$tmp" "$BIN"
echo "$voulu" > "$ETAT/commit"
log "installé $v"
