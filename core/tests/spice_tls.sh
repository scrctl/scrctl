#!/usr/bin/env bash
# Run the portable client against a disposable local TLS-only SPICE endpoint.
set -euo pipefail
cd "$(dirname "$0")/.."
export SCRCTL_SPICE_FIXTURE
SCRCTL_SPICE_FIXTURE=$(mktemp -d)
cleanup(){
  if [[ -n ${guest:-} ]];then kill "$guest" 2>/dev/null || :; wait "$guest" || :;fi
  rm -rf -- "$SCRCTL_SPICE_FIXTURE"
}
trap cleanup EXIT
umask 077
cargo test --locked -p spice-engine --test qemu --no-run
(
    cd "$SCRCTL_SPICE_FIXTURE"
    mkdir tls
    openssl req -x509 -newkey rsa:2048 -nodes -subj "/CN=Scrctl Test" -days 1 \
      -keyout tls/ca-key.pem -out tls/ca-cert.pem 2>/dev/null
    openssl req -newkey rsa:2048 -nodes -subj "/OU=PVE Cluster Node/O=Proxmox Virtual Environment/CN=localhost" \
      -keyout tls/server-key.pem -out tls/server.csr 2>/dev/null
    echo 'subjectAltName=DNS:localhost' >tls/ext
    openssl x509 -req -in tls/server.csr -CA tls/ca-cert.pem -CAkey tls/ca-key.pem \
      -CAcreateserial -days 1 -out tls/server-cert.pem -extfile tls/ext
    openssl rand -hex 6 | tr -d '\n' >ticket
)
nasm -f bin tests/spice-paint.asm -o "$SCRCTL_SPICE_FIXTURE/boot.img"
truncate -s 1440K "$SCRCTL_SPICE_FIXTURE/boot.img"
(
    cd "$SCRCTL_SPICE_FIXTURE"
    exec qemu-system-x86_64 "$@" -accel tcg -m 64 -nodefaults -display none -nic none \
      -qmp unix:control.sock,server=on,wait=off -device qxl-vga,max_outputs=2 -drive file=boot.img,format=raw,if=floppy,readonly=on -boot a \
      -object secret,id=testpass,file=ticket \
      -spice "addr=127.0.0.1,tls-port=26091,tls-channel=default,x509-dir=$PWD/tls,password-secret=testpass,image-compression=${COMPRESSION:-auto_glz}" \
      -debugcon file:boot.log -trace 'enable=input_event_*,file=input.log'
) &
guest=$!
for i in {1..100}; do
  kill -0 "$guest"
  [[ -s "$SCRCTL_SPICE_FIXTURE/boot.log" ]] && break
  sleep .1
done
test -s "$SCRCTL_SPICE_FIXTURE/boot.log"
cargo test --locked -p spice-engine --test qemu -- --ignored --nocapture
kill "$guest"
wait "$guest" || :
guest=
cd "$SCRCTL_SPICE_FIXTURE"
test "$(od -An -tx1 boot.log | tr -d ' \n')" = 010402
grep -q 'button left, down 1' input.log
grep -q 'button left, down 0' input.log
grep -Eq 'input_event_rel .*value 12' input.log
