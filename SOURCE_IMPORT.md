# Skyward-Extra R11 source import

This repository contains a source snapshot prepared from the local R11 project.
Original authorship, the GPL-3.0-or-later license, device configurations, tests,
fonts, resource licenses and build workflows are retained.

## Import scope

Included: Rust workspace and lockfile, assets, device configurations, resources,
slides, bilingual README files and GitHub build definitions.
Local QA directories, compiler output, firmware/Recovery images, credentials,
Android toolchains and session handoff documents are excluded.
The original source files were left unchanged. Import-only changes are this
file and the additional local-file entries in the upload copy's .gitignore.

## Validation status

This source import remains a development/QA-HOLD snapshot. The previous local
Android Release build and offline candidate checks passed. Native Linux host
acceptance and on-device validation remain separate outstanding work. Importing
the source does not publish a firmware release or change these results.
The archive was checked file-by-file against its prepared Git commit.
