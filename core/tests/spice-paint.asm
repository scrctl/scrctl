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
