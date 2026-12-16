# F800-linux-tools

**F800-linux-tools** is a Rust toolkit to parse, extract, modify, and repack SPI NOR flash dumps and `IMAGEWTY` SD-card firmware update images for **Allwinner ARM Cortex-A7** devices running **Tina Linux** (specifically **V837S / V851S / V851SE / V853 (`sun8iw21`)** devices such as the **F800** CarPlay / Android Auto head unit (also known as Bauhn/ALDI smart display for the car) with 16 MiB **XMC XM25QH128D** SPI NOR flash).

Modeled after `d1s-melis-tools`, adapted for ARM Cortex-A7 (`sun8iw21`) and Tina Linux partitions.

---

## Tools Overview

| Crate / Binary | Role |
|---|---|
| [`dump_tool`](dump_tool/src/main.rs) | Extract & repack full 16 MB SPI NOR flash dumps (`extract`, `pack`) |
| [`img_tool`](img_tool/src/main.rs) | Extract, pack, convert from dump, and create bootlogo-only Allwinner `IMAGEWTY` `.img` update files (`extract`, `pack`, `from-dump`, `bootlogo`) |
| [`xfel_spi_nor`](xfel_spi_nor/src/bin/xfel_spi_nor.rs) | Read, write, erase, detect, and reset SPI NOR flash over USB FEL (`1f3a:efe8`) for V851S/V853 (`0x00188600`) |
| [`fel_switcher`](fel_switcher/src/main.rs) | Bare-metal ARMv7-A (`armv7a-none-eabi`) SD-card SPL (`eGON.BT0`) that boots at sector 16 and jumps into BROM USB FEL mode |
| [`nor_dumper`](nor_dumper/) | Bootable SD card images that back up the SPI NOR flash using only U-Boot (no FEL, PC connection or Linux needed) |
| [`aw-core`](aw-core/src/lib.rs) | Core library: `mtdparts` layout, `eGON.BT0`, `sunxi-package`, U-Boot `env`, Android `boot.img`, SquashFS (`backhand`), `bootlogo` JPEG, and `IMAGEWTY` |

---

## Download Command-Line Tools

Download the package for your platform from [GitHub Releases](https://github.com/Gamadril/F800-linux-tools/releases/latest) and extract it.

| Platform | Package |
|---|---|
| Linux x86_64 | `f800-linux-tools-linux-x86_64.tar.gz` |
| macOS Apple Silicon | `f800-linux-tools-macos-aarch64.tar.gz` |
| Windows x86_64 | `f800-linux-tools-windows-x86_64.zip` |

Run the commands below from the extracted package directory, which contains the executables in `bin/`, helper scripts, and `fel_switcher.bin`.
On Windows, run the tools in PowerShell with the `.exe` suffix, for example `.\bin\img_tool.exe`.
Windows packages include PowerShell (`.ps1`) helpers; Linux and macOS packages include Bash (`.sh`) helpers.

---

## Quick Start: Change Boot Logo Only (SD Card Update)

Based on the reverse-engineered `/usr/bin/cdr` updater, any `.img` file in the root of a FAT32 SD card (`/mnt/extsd/`) is checked for a 40-byte `md5sum <32hex>\n` trailer and flashed per partition.

The easiest way to replace the boot logo is to use the [web bootlogo generator](https://gamadril.github.io/F800-linux-tools/), with no tools to download or install.
Open your image, crop/resize it to `1024×600`, and download `bootlogo_update.img`.

For command-line use, download and extract the release package above, then generate the same bootlogo-only SD update from your own `1024×600` baseline JPEG:

```bash
# Create the update containing your replacement boot logo
./bin/img_tool bootlogo my_logo_1024x600.jpg bootlogo_update.img
```

In Windows PowerShell:

```powershell
.\bin\img_tool.exe bootlogo my_logo_1024x600.jpg bootlogo_update.img
```

With either method, copy `bootlogo_update.img` to the root folder of a FAT32 SD card, insert it into the running unit, and confirm the upgrade prompt to replace the boot logo.

> [!WARNING]
> Flashing firmware is at your own risk and can leave the device unusable.
> Bootlogo-only updates work only on units with a `bootlogo` partition; see [Device Variants](#device-variants).

---

## Device Variants

F800 units exist with different partition layouts, visible in the `mtdparts` line of `env.txt` after `dump_tool extract`.

| Layout | `mtdparts` | Boot logo |
|---|---|---|
| With `bootlogo` partition | `...,512K(userdata),128K(bootlogo),0K(UDISK)` | `bootlogo` partition at `0xFE0000` |
| Without `bootlogo` partition | `...,512K(userdata),0K(UDISK)` | JPEG file in the rootfs, e.g. `/usr/share/images/bootlogo.jpg` shown by `/usr/bin/bootPlay` |

The `cdr` updater writes the `BOOTLOGO_FEX0000` item to `/dev/by-name/bootlogo`.
On units without that partition, a bootlogo-only update (web tool or `img_tool bootlogo`) cannot find its target and stops at 0%.
`dump_tool extract` and `img_tool from-dump` print a warning for such layouts.

To change the logo on these units, replace the logo file in `rootfs.bin.out/` (e.g. `usr/share/images/bootlogo.jpg`) and build a rootfs update:

```bash
./bin/img_tool from-dump --only rootfs out_dump logo_update.img
```

This rewrites the whole rootfs partition, so keep a full SPI NOR backup and the [FEL recovery tools](#3-usb-fel-spi-nor-tool-xfel_spi_nor) at hand.

---

## Usage

### 1. Full SPI NOR Dump (`dump_tool`)

```bash
# Extract full 16 MB SPI NOR dump
./bin/dump_tool extract -v dumps/EN25QH128.BIN out_dump

# Repack extracted directory back into a 16 MB SPI NOR dump
# (Unmodified trees repack byte-for-byte identically; modified env.txt, bootlogo.jpg,
#  boot.bin.out/kernel.img, package.bin.out/*.bin, package.bin.out/dtb.dts, rootfs.bin.out/,
#  or userdata.bin.out/ are automatically rebuilt)
./bin/dump_tool pack -v out_dump repacked.bin
```

**Extracted layout (`out_dump/`):**
```text
layout.json               # Partition layout parsed from U-Boot env mtdparts
.aw-original.bin          # Original dump template, preserving gaps/opaque bytes
boot0.bin                 # 0x000000 (64K)    eGON.BT0 SPL
package.bin               # 0x010000 (448K)   sunxi-package (TOC1)
package.bin.out/          #   optee.bin, u-boot-lzma.bin, dtb.bin
                          #   dtb.dts: readable device tree source decompiled from dtb.bin
env.bin                   # 0x080000 (128K)   U-Boot environment partition
env.txt                   #   editable key=value U-Boot environment
boot.bin                  # 0x0A0000 (2368K)  Tina Linux kernel in Android boot.img format
boot.bin.out/             #   kernel.img
rootfs.bin                # 0x2F0000 (12736K) SquashFS (XZ) rootfs
rootfs.bin.out/           #   extracted Linux rootfs + manifest.tsv
userdata.bin              # 0xF60000 (512K)   JFFS2 userdata partition (/data)
userdata.bin.out/         #   extracted settings files (e.g. userConfig.bin) + manifest.tsv
bootlogo.bin              # 0xFE0000 (128K)   raw bootlogo partition
bootlogo.jpg              #   extracted 1024x600 baseline JPEG
```

> [!NOTE]
> **Device tree (`dtb.dts`):** every device tree in `package.bin` is also written as editable source next to its `.bin`.
> Edit `dtb.dts` and run `pack`: it is compiled back into the package only when its content really changed
> (comment and formatting edits keep the original binary byte-for-byte), and the original `dtc -p` style padding is preserved.
> Edit either `dtb.bin` or `dtb.dts`, not both (`pack` refuses), and the result must still fit the package slot.
> The built-in compiler supports nodes, labels, `&label`/`&{/path}` references, `/bits/`, `[bytes]`, `(1 << 5)` expressions,
> `/delete-node/`, `/delete-property/` and `&label { }` blocks (after the node defining the label);
> `/include/`, the C preprocessor and `/plugin/` overlays are not supported.

> [!NOTE]
> **SquashFS on Windows:** Linux permissions, ownership, symbolic-link targets and special files (such as device nodes) are preserved in `rootfs.bin.out/manifest.tsv`.
> Symbolic links and special files are recorded there instead of being created on the Windows filesystem; repacking restores them inside SquashFS.
> Edit the manifest to change this metadata, and keep it together with the extracted `.aw-*` metadata files.
> New Windows files default to mode `0644`, and directories to `0755`.
> Extraction does not require administrator privileges or Developer Mode.

> [!NOTE]
> **JFFS2 userdata (`userdata.bin.out/`):** extraction reads the live files the way the kernel sees them.
> Its `manifest.tsv` keeps permissions, ownership and times; symbolic links and special files are recorded only there.
> When the tree is modified, `pack` writes a fresh uncompressed JFFS2 image with 64 KiB erase blocks that must fit the partition.
> Deleted and superseded data from the original log is dropped; an unmodified tree keeps the original bytes.

### 2. SD Update Images (`img_tool`)

```bash
# Build a full (or filtered) SD update .img from an extracted dump directory
./bin/img_tool from-dump -v out_dump firmware_update.img
./bin/img_tool from-dump -v --only bootlogo,rootfs out_dump custom_update.img

# Extract an existing IMAGEWTY .img (verifies md5sum trailer and unpacks nested items)
./bin/img_tool extract -v firmware_update.img out_img

# Repack an extracted IMAGEWTY directory back into a .img with fresh md5sum trailer
./bin/img_tool pack -v out_img repacked_update.img

# Build or extract a bootlogo-only image directly
./bin/img_tool bootlogo custom_1024x600.jpg bootlogo_update.img
./bin/img_tool bootlogo --extract bootlogo_update.img extracted_logo.jpg
```

#### Browser / WebAssembly Bootlogo Generator (`web/`)

Open the [web bootlogo generator](https://gamadril.github.io/F800-linux-tools/).

Open or drag-and-drop any image, crop/resize it to `1024×600`, and download a ready-to-flash `bootlogo_update.img`.
The browser tool loads the WebAssembly version of `img_tool` from `img_tool.wasm` alongside `app.js`.

### 3. USB FEL SPI NOR Tool (`xfel_spi_nor`)

For boards in USB FEL mode (`1f3a:efe8`, SoC ID `0x00188600` V851S/V853):

```bash
./bin/xfel_spi_nor version                  # Chip ID + detected SPI NOR name & size
./bin/xfel_spi_nor spinor                   # SPI NOR name + size in bytes
./bin/xfel_spi_nor read 0 0x1000000 dump.bin
./bin/xfel_spi_nor write --dry-run 0 repacked.bin
./bin/xfel_spi_nor write --yes 0 repacked.bin  # erase, program, read back and verify
./bin/xfel_spi_nor reset                    # Watchdog soft-reset
```

On Linux and macOS, use the helper scripts in the extracted package directory:

* `./xfel_spinor_dump.sh [output.bin]`
* `./xfel_spinor_recovery.sh <flash_dump.bin>`
* `./extract_dump.sh <dump.bin>`
* `./pack_dump.sh [output.bin]`

On Windows, use the corresponding PowerShell helpers:

```powershell
.\xfel_spinor_dump.ps1 dump.bin
.\xfel_spinor_recovery.ps1 flash_dump.bin
.\extract_dump.ps1 dump.bin
.\pack_dump.ps1 repacked.bin
```

### 4. SD Card FEL Switcher (`fel_switcher`)

Bare-metal ARMv7-A (`armv7a-none-eabi`) `eGON.BT0` SPL image that forces the V851S/V853 into USB FEL mode when booted from an SD card.

Built specifically for the **F800-MAIN-V2.0** board.
On this board, **PH0 is the power-hold GPIO** and must be driven high to keep the device powered after releasing the power button.
The switcher drives PH0 high at the start of the reset handler, before stack setup and entry into FEL.

```bash
# Write the release package's FEL image to SD card sector 16 (8 KiB offset):
sudo dd if=fel_switcher.bin of=/dev/sdX bs=1024 seek=8 conv=notrunc
```

`/dev/sdX` is a placeholder for the SD card's whole-device path on Linux, such as `/dev/sda` or `/dev/mmcblk0`, rather than a partition such as `/dev/sda1`.
Use `lsblk -p -o NAME,SIZE,MODEL,MOUNTPOINTS` to identify the card and verify its size and model before replacing `/dev/sdX` in the command.

### 5. SD Card NOR Dumper (`nor_dumper`)

Bootable SD card images that back up the 16 MiB SPI NOR (stock firmware) without FEL, a PC connection or Linux.
Only U-Boot runs: it executes the script `nordump.scr` from the card's FAT partition, reads the whole flash and saves it on the same card.
Nothing is ever written to the flash.

| Image | Use |
|---|---|
| [`nor_dumper_backlight.img`](nor_dumper/nor_dumper_backlight.img) | F800: the backlight (PD7) turns on at the start and off when finished (success or failure) |
| [`nor_dumper.img`](nor_dumper/nor_dumper.img) | Other V851S/V853-family boards with unknown wiring: touches no GPIO and shows no progress; wait about a minute |

1. Write the image to an SD card (whole device, erases the card).
   The image is about 1 MB; the card gets a 40 MiB FAT16 partition labelled `NORDUMP`.

   ```bash
   sudo dd if=nor_dumper/nor_dumper_backlight.img of=/dev/sdX bs=1M conv=fsync
   ```

   balenaEtcher should work too.
2. Insert the card into the F800 and power it on.
   The SD card has priority over the NOR, so nothing else needs to be done.
3. When the backlight goes off, disconnect the power (the power button does nothing here).
4. On a PC, copy `nordump.bin` (the flash) and `nordump.log` from the `NORDUMP` partition.

`nordump.log` contains `result=ok` with `size` and `sha256` of the dump, or `result=failed` with an `error` (no or unknown flash, read error, partition full).
Progress and errors also go to UART0 (115200 8N1).

Limits: flash up to 32 MiB, and the flash chip must be known to U-Boot (an unknown chip shows its JEDEC ID on UART0).

The images contain U-Boot (GPL-2.0+, OpenIPC u-boot-allwinner with F800 patches) and are built from [f800-buildroot](https://github.com/Gamadril/f800-buildroot) (see its "NOR dumper" section):

```bash
make O=output-nordumper f800_nordumper_defconfig && make O=output-nordumper
```
