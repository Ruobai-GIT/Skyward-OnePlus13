# Skyward-OnePlus13

English | [简体中文](README.zh-CN.md)

A OnePlus 13 (PJZ110) focused Rust Android recovery fork based on Skyward. This repository is an **R11 QA-HOLD development snapshot**, not a production release.

## Target and status

| Item | Status |
| --- | --- |
| Device | OnePlus 13 / PJZ110 |
| Device configuration | `devices/dodge.toml`; internal codename `OP5D0DL1` |
| WLAN | Validated, but still marked experimental |
| Android Release build | Pre-rename snapshot passed in the recorded local build |
| Offline image candidate checks | Pre-rename snapshot passed in the recorded local QA run |
| Linux host acceptance | 1,340 passed, 5 failed, 1 ignored; exit code 101 |
| On-device release validation | Pending |
| Package/device identity alignment | Pending; configuration, ramdisk and release naming must agree |
| AVB / OEM trust validation | Not established; candidate carries no AVB signing claim |
| Release eligibility | **HOLD** |

The device configuration and successful WLAN validation do not establish that the complete image has passed device acceptance. Do not treat this QA snapshot as a ready-to-flash release. No official firmware release is published from this snapshot.

The in-app update endpoint now targets this repository. The repository is currently private and has no Releases; the update client sends no GitHub credentials, so checking for updates currently returns GitHub 404.

## Recovery features

The Recovery home page retains the core recovery workflows: data decryption, package installation, backup and restore, mount, wipe, dual boot, slot and reboot controls, USB/MTP file transfer, and settings. Ordinary startup presents the data-decryption flow before returning to the Recovery home page when ready.

Additional interfaces in this branch include:

- **Root module manager:** bounded metadata scanning under `/data/adb/modules`, with enable/disable controls and a remove marker. It does not run module scripts or recursively delete module contents.
- **Static document browser:** reads text documents, follows links and handles basic forms. It does not implement JavaScript, full CSS, image layouts, downloads, uploads or complex sign-in flows, and it does not persist credentials.
- **Create file or folder:** creates one new entry in an eligible internal-storage directory. Creation is exclusive: an existing entry is not overwritten, and parent directories are not created recursively.
- **Terminal, calculator and clock.**
- Light/dark themes and the existing multilingual interface.

The former desktop-style launcher, book library, music player and game launcher are not part of the current Recovery interface. The home screen is the Recovery interface; these removed experiences should not be inferred from older screenshots or upstream documentation.

## Build environment

The repository pins Rust in `rust-toolchain.toml` and targets Android API 30 with Android NDK r29. The GitHub Actions workflow builds configured device targets and runs host/Android checks. `devices/dodge.toml` is the PJZ110 candidate configuration; its identity chain still needs to be aligned in the final packaged ramdisk and artifact naming.

The recorded local Android Release build and offline candidate checks passed. The full Linux host run did not pass: 1,340 tests passed, 5 failed and 1 was ignored (exit 101). A separate ordinary Linux build also hits the workspace's `unused_dependencies = deny` checks for the Android/test-gated `skyward-root-modules` and `skyward-startup` dependencies. Device acceptance remains pending. These results are intentionally kept separate; an Android build or offline package check is not a substitute for host acceptance or on-device validation.

## Source and license

This fork retains the upstream authorship notices, resource licenses and GPL-3.0-or-later license. See [SOURCE_IMPORT.md](SOURCE_IMPORT.md) for the source-import scope and QA status.

[GPL-3.0-or-later](LICENSE)
