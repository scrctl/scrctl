#!/usr/bin/env bash
# Linux, isolated QEMU + X11. No guest image, external listener or user clipboard.
set -euo pipefail
viewer=$(realpath "${1:?usage: spice_viewer.sh /path/to/scrctl [QEMU firmware options...]}")
shift
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
cat > paint.asm <<'ASM'
bits 16
org 0x7c00
mov ax, 0x0013
int 0x10
mov ax, 0xa000
mov es, ax
cld
mov al, 1                   ; blue on boot
paint:
xor di,di
mov cx,64000
rep stosb
mov dx,0xe9
out dx,al                   ; independent record of each VGA fill
xor ah,ah
int 0x16
cmp al, 'a'
jne other
mov al, 4                   ; red
jmp paint
other:
mov al, 2                   ; green
jmp paint
times 510-($-$$) db 0
dw 0xaa55
ASM
nasm -f bin paint.asm -o boot.img
truncate -s 1440K boot.img

cat > session <<'BASH'
set -euo pipefail
viewer=$1
mode=$2
shift 2
args=()
case "$mode" in
    readonly) args=(--view-only) ;;
    noagent) args=(--clipboard --resize-guest) ;;
esac
qemu-system-x86_64 "$@" -accel tcg -m 64 -nodefaults -display none -nic none \
    -device qxl-vga -drive file=boot.img,format=raw,if=floppy,readonly=on -boot a \
    -spice "unix=on,addr=$PWD/view.sock,disable-ticketing=on" \
    -trace 'enable=input_event_*,file=qemu.trace' -debugcon file:boot.log &
server=$!
cleanup() {
    if [[ -n ${client:-} ]]; then kill "$client" 2>/dev/null || true; fi
    if [[ -n ${server:-} ]]; then kill "$server" 2>/dev/null || true; fi
    wait || true
}
trap cleanup EXIT
for i in {1..100}; do
    [[ -s boot.log && -S view.sock ]] && break
    sleep .1
done
test -s boot.log
"$viewer" --target-type spice --socket "$PWD/view.sock" "${args[@]}" &
client=$!
for i in {1..100}; do
    id=$(xdotool search --onlyvisible --class '^Scrctl$' | head -1 || true)
    [[ -n $id ]] && break
    kill -0 "$client"
    sleep .1
done
test -n "$id"
xdotool windowfocus "$id"
if [[ $mode == noagent ]]; then
    xdotool getwindowname "$id" | grep -q 'waiting for guest capabilities'
fi
# Sample the rendered window, independently of the guest debug port.
expect_pixel() {
    for i in {1..40}; do
        pixel=$(import -silent -window "$id" miff:- | convert - -depth 8 -format '%[hex:p{450,300}]' info:)
        [[ $pixel == "$1"* ]] && return 0
        sleep .1
    done
    echo "expected $1, got $pixel" >&2
    return 1
}
expect_pixel 0000A8
xdotool key a
if [[ $mode != readonly ]]; then expect_pixel A80000; fi
xdotool key b
if [[ $mode != readonly ]]; then expect_pixel 00A800; fi
xdotool mousemove --window "$id" 230 160 click 1
sleep .2
xdotool mousemove_relative -- 20 18
sleep .2
xdotool mousemove_relative -- 10 10
xdotool click 3
sleep .4
if [[ $mode == readonly ]]; then expect_pixel 0000A8; fi
kill "$server"
wait "$server" || true
server=
wait "$client"
client=
bytes=$(od -An -tx1 boot.log | tr -d ' \n')
if [[ $mode == readonly ]]; then
    [[ $bytes == 01 ]]
    if grep -Eq 'input_event_(btn|key|rel|abs)' qemu.trace; then exit 1; fi
else
    [[ $bytes == 010402 ]]
    grep -q 'button right, down 1' qemu.trace
    grep -q 'button right, down 0' qemu.trace
    grep -Eq 'input_event_rel .*value -?[1-9]' qemu.trace
fi
echo "$mode guest=$bytes OK"
BASH

for mode in control readonly noagent; do
    mkdir "$mode"
    cp boot.img "$mode/"
    (cd "$mode" && timeout 35 xvfb-run -a bash -x ../session "$viewer" "$mode" "$@" 2>test.log) ||
        { tail -25 "$mode/test.log" >&2; tail -20 "$mode/qemu.trace" >&2; exit 1; }
done
