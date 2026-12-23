# i440FX PAM1 unlock shim for Windows 7 UEFI

Modern OVMF (EDK2 `edk2-stable202408` and newer, after commit `ab069d5` removed `VbeShim`) leaves i440FX `PAM1` (`0x5A`) at `0x00` and does not expose `EFI_LEGACY_REGION2_PROTOCOL`. [UefiSeven](https://github.com/manatails/uefiseven) tries `LegacyRegion` protocols and fixed MTRRs to unlock `0xC0000`, so it aborts with `Unable to unlock VGA ROM memory at C0000` on both QEMU `-M pc` and `natemu`.

`pam_unlock.c` builds a ~2.5 KB UEFI chainloader that checks for the Intel 82441FX host bridge (`8086:1237` at `00:00.0`), writes `0x33` to `PAM1` (`0xC0000–0xC7FFF` RW), and chainloads `\EFI\Microsoft\Boot\uefiseven.efi` from the same ESP.

## Build (macOS with Homebrew LLVM + Rust's `rust-lld`)

```sh
/opt/homebrew/opt/llvm/bin/clang --target=x86_64-unknown-windows \
  -ffreestanding -fno-stack-protector -mno-red-zone -Os \
  -c tools/boot/pam-unlock/pam_unlock.c -o /tmp/pam_unlock.o

"$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld" \
  -flavor link /subsystem:efi_application /entry:efi_main /nodefaultlib \
  /out:/tmp/pam_unlock.efi /tmp/pam_unlock.o
```

## Guest ESP layout (with UefiSeven)

Inside `\EFI\Microsoft\Boot\` on the Windows 7 ESP:

- `bootmgfw.efi` — `pam_unlock.efi`
- `uefiseven.efi` — UefiSeven `bootx64.efi`
- `uefiseven.original.efi` — Microsoft's original `bootmgfw.efi`
- `UefiSeven.ini` — `[config]` with `skiperrors=1`

## VM config notes for Windows 7

- `[machine] hyperv = false` (required for `vcpus >= 2`; Windows 7's `hal.dll` skips reserving page 0 on UEFI when Hyper-V `"Hv#1"` is advertised).
- `[display] device = "virtio-gpu"` (exposes PCI class `030000` and the legacy VGA register file on `0x3B0–0x3DF` so Windows 7's `vga.sys` binds and draws through the BAR0 linear framebuffer until a native driver is installed).

## Patching the ESP on a `qcow2` or `raw` disk (macOS)

You don't need to convert the whole disk or boot a Linux VM — extract only the ~100 MiB FAT32 ESP, edit it via `hdiutil`, and write just those clusters back in-place:

1. Find the ESP partition's byte offset and size (GPT type `C12A7328-F81F-11D2-BA4B-00A0C93BC93B`, e.g. from the GPT header at LBA 1–33).
2. Extract the ESP (replace `file.driver=qcow2` with `file.driver=raw` for a raw image):
   ```sh
   qemu-img convert -O raw \
     --image-opts "driver=raw,offset=$OFF,size=$SIZE,file.driver=qcow2,file.file.driver=file,file.file.filename=disk.qcow2" \
     esp.img
   ```
3. Mount `esp.img`, copy the files above into `/tmp/esp/EFI/Microsoft/Boot/`, and detach:
   ```sh
   DEV=$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nobrowse -mountpoint /tmp/esp esp.img | awk 'NR==1{print $1}')
   # copy bootmgfw.efi / uefiseven.efi / uefiseven.original.efi / UefiSeven.ini
   hdiutil detach "$DEV"
   ```
4. Write only the modified ESP clusters back into `disk.qcow2`:
   ```sh
   qemu-img convert -n -f raw esp.img \
     --target-image-opts "driver=raw,offset=$OFF,size=$SIZE,file.driver=qcow2,file.file.driver=file,file.file.filename=disk.qcow2"
   ```

Alternatively, from inside Windows or WinPE (`mountvol S: /S`) or the UEFI Shell (`fs0:`), copy the files directly onto the ESP.
