# Skyward-OnePlus13 R11 source import

This repository is the `Skyward-OnePlus13` source snapshot prepared from the local R11 project for the OnePlus 13 / PJZ110 candidate (`OP5D0DL1`). Original authorship, the GPL-3.0-or-later license, device configurations, tests, fonts, resource licenses and build workflows are retained.

## Import scope

Included: Rust workspace and lockfile, assets, device configurations, resources, slides, bilingual README files and GitHub build definitions. The `devices/dodge.toml` configuration describes the PJZ110 candidate and keeps WLAN enabled as an experimental feature.

Local QA directories, compiler output, firmware/Recovery images, credentials, Android toolchains and session handoff documents are excluded. The original source files were left unchanged in the source workspace; this upload copy contains only the project-name, self-update URL, documentation and test-fixture synchronisation needed for the renamed repository and current feature description.

## Validation status

This source import remains a development/QA-HOLD snapshot. The recorded local Android Release build and offline candidate image checks passed. WLAN has been validated, but the feature remains marked experimental in the device configuration and documentation. That validation does not establish complete device acceptance.

The full Linux host run recorded 1,340 passed, 5 failed and 1 ignored tests, with exit code 101. A separate ordinary Linux build also encountered the workspace's `unused_dependencies = deny` checks for the Android/test-gated `skyward-root-modules` and `skyward-startup` dependencies. On-device release validation, package/device identity alignment, AVB/OEM trust validation and formal delivery remain pending or unestablished. The candidate is therefore not a production firmware release.

Importing this source does not publish firmware, change the recorded QA results or establish that the image is ready to flash. The archive was checked file-by-file against its prepared Git commit.
