# Security policy

## Reporting a vulnerability

Please report it **privately**, not in a public issue.

Go to the **Security** tab of this repository, choose **Report a vulnerability**, and fill in the form. Only you and the maintainer can see the report.

Can't use the form (for example in a private repository)? Write to hello@ludalunizz.com instead, with "Security" in the subject.

Please include:

- what happens and why you think it is a security problem,
- the steps to reproduce it,
- the Gyro version (the commit or release) and your system.

You will get an acknowledgement as soon as I see the report. For a verified problem I aim to have a fix released within about 90 days, and I will tell you if it will take longer. If you want to be credited in the release notes, say so.

## Supported versions

Only the latest release (or the latest `main`, while there is no release) gets security fixes.

## What is in scope

- Reading 3D files, which can come from anywhere: the readers in `src/load.rs` and the meshoptimizer decoder they call. Files (Nautilus) runs `gyro --thumbnail` on the 3D files in every folder you open, so a file gets read without you opening it. A crafted file that makes Gyro crash, run code, or read or write files other than its own output is in scope.
- Starting `solidcraft-cli` and `blender` for the formats they convert: they get an argument list (no shell), Blender runs with `-Y` so the scripts a `.blend` file carries never run, and their output goes to a new file name in the per-user runtime folder.
- `packaging/install.sh` and the files it installs.

Gyro uses no network and no credentials.

## What is not a vulnerability by itself

- Bugs in SolidCraft or Blender when they open a malicious file: report those upstream.
- Large or complex files using a lot of CPU, RAM or time (when making a thumbnail, a converter is stopped after 120 s).
- A file that opens wrong or not at all.

## Disclosure

Please give me the time above before you publish details. When a fix is released I will publish a GitHub security advisory that names the affected versions.
