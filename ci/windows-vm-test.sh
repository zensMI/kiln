#!/usr/bin/env bash
# Runs inside WSL on a Windows runner: kiln (Linux) drives the Windows OpenSSH
# server over the qemu-ssh engine. The sshd default shell must be Git Bash.
set -eu
cd "$(dirname "$0")/.."

host_ip=$(ip route show default | awk '{print $3}')
repo=/tmp/kiln-win-repo
rm -rf "$repo"
mkdir -p "$repo"

cat > "$repo/kiln.toml" <<EOF
[project]
name = "win-vm"
output_dir = "dist/ci"

[env]
secrets_file = ".secrets"

[targets.win]
engine = "qemu-ssh"
cmd = "mkdir -p out && echo hello-from-windows > out/hello.txt && test -n \"\$MY_SECRET\""
artifacts = ["out/*.txt"]

[targets.win.vm]
host = "$host_ip"
user = "${KILN_WIN_USER:-runneradmin}"
port = 22
key = "/tmp/vmkey"
remote_dir = "C:/kiln/work"
ready_timeout_secs = 120
EOF

printf 'MY_SECRET=top-secret\n' > "$repo/.secrets"
chmod +x bin/kiln
./bin/kiln run --repo "$repo" --json > /tmp/kiln-win-report.json
cat /tmp/kiln-win-report.json
grep -q '"status": "ok"' /tmp/kiln-win-report.json
test "$(cat "$repo/dist/ci/win/hello.txt")" = hello-from-windows
./bin/kiln verify --repo "$repo"
