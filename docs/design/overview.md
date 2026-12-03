# How natemu works

natemu runs an unmodified x86-64 operating system on an Apple Silicon Mac inside a Hypervisor.framework VM. A small
resident runtime (`crates/runtime`) runs at EL1 in that VM; guest x86 code is translated to ARM64 by natemu's fork of FEX's compiler
(`fexc`, on the host) and runs at EL0. The Mac's hardware does what QEMU TCG does in software: guest page tables become
real (shadow) page tables, Apple's TSO mode gives x86 memory ordering, and exceptions, system calls and interrupts are
taken inside the VM. The host process (`crates/host`, the `natemu` command in `crates/cli`) loads the guest, compiles
code on request and runs the devices. Decisions and their reasons: [decisions](decisions.md).

## Translation

## Memory

## Interrupts and SMP

## Interpreter

## Devices

## Boot and UEFI

## Floating point
