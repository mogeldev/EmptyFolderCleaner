# Empty Folder Cleaner (Rust)

[![Build Status](https://github.com/mogeldev/EmptyFolderCleaner/actions/workflows/build.yml/badge.svg)](https://github.com/mogeldev/EmptyFolderCleaner/actions/workflows/build.yml)

Finds empty folders (including entire empty folder trees) and deletes them –
as a **native application without any runtime** for **Windows 10 and 11**
(32 and 64 bit).

## About

| | |
|---|---|
| Version | **0.3.0** |
| Author | **mogeldev** |
| License | MIT (see [LICENSE](LICENSE)) |

In the app, "About…" shows version and author; the exe also carries them as
version info. For a new release, update `version` in `Cargo.toml`.

## Building

Requirements: Rust (MSVC toolchain) and the Windows SDK.

```powershell
cargo build --release
```

```powershell
cargo build --release --target i686-pc-windows-msvc
```

The exe is `target\release\EmptyFolderCleaner.exe` (32-bit:
`target\i686-pc-windows-msvc\release\`). It is a single file that needs no
runtime. `cargo test` runs the tests; `cargo test -- --ignored` also tests the
Recycle Bin (leaves one empty folder in it).

## Files

| File | Purpose |
|---|---|
| `src/folders.rs` | Scan and delete logic, tests |
| `src/main.rs` | Win32 window |
| `build.rs`, `app.manifest` | Version info and manifest |

## Usage

1. Choose the **start folder** via "Browse…" (relative paths are converted to
   absolute ones).
2. **Scan** – the scan runs in a background thread; the UI stays responsive.
   The progress bar runs as a marquee.
3. Empty folders found appear checked in the list.
4. **Delete checked** – by default to the **Recycle Bin** ("Move to Recycle
   Bin" checkbox). Unchecked, folders are deleted permanently; the
   confirmation then defaults to "No". The progress bar shows the status,
   **Cancel** stops the deletion.
5. Double-clicking an entry opens the folder in Explorer.
6. **About…** shows version and author.

## What counts as "empty"?

A folder is empty if it contains **no files** – not even in its subfolders.
A folder that only contains empty subfolders is therefore detected as well,
so entire empty trees disappear. Hidden files (e.g. `desktop.ini`,
`Thumbs.db`) count as files.

## Safety

- **Warning for system areas:** if the start folder is a drive root, or
  contains or lies within `%SystemRoot%`, the program folders,
  `%ProgramData%`, `%APPDATA%` or `%LOCALAPPDATA%`, the program asks before
  scanning. Windows or programs expect some empty folders there.
- Every folder is checked again right before deletion: only folders that are
  really empty are removed.
- Deletion always goes **deepest first** (children before their parents) –
  the scan already produces this order.
- **Links/junctions** are not followed (no endless loops) and never reported
  as empty.
- Unreadable folders are treated as **not empty** to be safe.
- Errors are collected and shown with their cause at the end (the first 20)
  instead of aborting.
- **Recycle Bin on network/USB drives:** if a drive has no Recycle Bin,
  Windows deletes permanently without asking. Since only empty folders are
  affected, no data is lost.

## Windows notes

- **Windows 7 / 8 are not supported:** current stable Rust targets Windows 10
  and later.
- **32-bit exe on 64-bit Windows** sees `SysWOW64` instead of `System32`
  (WOW64). Use the 64-bit exe there.
- **Long paths (> 260 characters):** scanning and permanent deletion work. The
  Recycle Bin does not support them; such folders are reported as errors.
