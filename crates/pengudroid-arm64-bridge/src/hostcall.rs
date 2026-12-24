//! Call an arbitrary x86_64 host function from the interpreter using the saved guest
//! register mapping (AArch64 x0..x5 / v0..v7 -> System V rdi..r9 / xmm0..xmm7).

#![cfg(target_arch = "x86_64")]

use crate::trampoline::HostRegs;
use core::arch::global_asm;

// SAFETY: the assembly preserves callee-saved registers and follows the System V ABI.
unsafe extern "C" {
    pub fn pd_call_host(func: usize, frame: *mut HostRegs);
}

global_asm!(
    r#"
    .text
    .globl pd_call_host
    .type pd_call_host,@function
pd_call_host:
    .intel_syntax noprefix
    push rbp
    mov rbp, rsp
    push rbx
    sub rsp, 264
    mov rbx, rsi
    mov rax, rdi
    mov rcx, [rbx+56]
    test rcx, rcx
    jz .Lpd_no_stack
    cmp rcx, 32
    jbe .Lpd_stack_count_ok
    mov rcx, 32
.Lpd_stack_count_ok:
    mov rsi, [rbx+48]
    mov rdi, rsp
    cld
    rep movsq
.Lpd_no_stack:
    mov rdi, [rbx+0]
    mov rsi, [rbx+8]
    mov rdx, [rbx+16]
    mov rcx, [rbx+24]
    mov r8, [rbx+32]
    mov r9, [rbx+40]
    movdqu xmm0, [rbx+64]
    movdqu xmm1, [rbx+80]
    movdqu xmm2, [rbx+96]
    movdqu xmm3, [rbx+112]
    movdqu xmm4, [rbx+128]
    movdqu xmm5, [rbx+144]
    movdqu xmm6, [rbx+160]
    movdqu xmm7, [rbx+176]
    call rax
    mov [rbx+192], rax
    movdqu [rbx+208], xmm0
    add rsp, 264
    pop rbx
    pop rbp
    ret
    .att_syntax prefix
    .size pd_call_host, .-pd_call_host
    "#
);
