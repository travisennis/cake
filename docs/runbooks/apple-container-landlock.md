# Apple Container Landlock Probe

Use this runbook to install or verify Apple [`container`](https://github.com/apple/container) on an Apple-silicon Mac and probe the Landlock ABI of its Linux guest. It is a host-side procedure: prefer an ordinary Terminal outside Cake, another agent sandbox, or a container. A Cake session with a read-only grant for the application-support root can also run it; the default sandbox cannot.

This runbook covers the ABI probe and how to build Cake in the verified guest for the manual Linux matrix in [CI Runner Images](ci-runner-images.md).

## What this proves

Apple `container` 1.7.1 runs Linux guests in lightweight VMs. Its recommended Kata 6.18 kernel has Landlock compiled in, and the default runtime boots with `lsm=lockdown,capability,landlock,yama,apparmor`. The current runtime path is unconfined, so the probe should reach the Landlock syscall directly.

Cake's Linux sandbox uses a Landlock ABI V5 ruleset. The guest must therefore report ABI 5 or newer. The 1.7.1 recommended kernel should report 7; record the actual value rather than assuming it.

Do not add Docker's `--security-opt seccomp=unconfined` or `--privileged`. Apple `container` does not expose those flags, and neither is needed for this probe.

## Prerequisites

- Apple-silicon Mac. The 1.7.1 release documents macOS 26 or later; macOS 27 is newer than that stated floor but is not covered by the release notes.
- Administrator access for the signed installer.
- Network access. The package is about 170 MB; the first start can download a roughly 676 MB kernel archive, a roughly 166 MB init image, and the Python image.
- Enough free disk for the package, kernel, init image, and test image. Allow at least 2 GB.

Run from Terminal.app, iTerm2, or another ordinary local shell. Cake's macOS sandbox denies `~/Library/Application Support/com.apple.container` by default, so a `container run` started from Cake's Bash tool fails unless the app root is granted, while `container system status` still succeeds. Add the app root to `[sandbox].read_only` to run the probe from Cake. The usual symptom is a path under `.../com.apple.container/content/blobs/sha256/...` followed by `Error: content at path ...` or `Operation not permitted`.

## Fast path when `container` is already installed

Check the CLI and service first:

```sh
container --version
container system status
```

If the version is 1.7.1 or newer and the status reports `running`, skip to [Probe the guest](#probe-the-guest). If the service is not running, run the start command in [Install, start, and verify](#install-start-and-verify).

## Install, start, and verify

Pin the release used by this runbook:

```sh
set -euo pipefail
CONTAINER_VERSION=1.7.1
PKG="/tmp/container-${CONTAINER_VERSION}-installer-signed.pkg"

curl --fail --location --retry 3 \
  "https://github.com/apple/container/releases/download/${CONTAINER_VERSION}/container-${CONTAINER_VERSION}-installer-signed.pkg" \
  -o "$PKG"

pkgutil --check-signature "$PKG"
sudo installer -pkg "$PKG" -target /
hash -r
container --version
```

The signed package installs the CLI under `/usr/local/bin`. There is no Homebrew cask. Apple's recommended kernel is installed separately from the package.

Start the service and install the recommended kernel if it is absent:

```sh
container system start --enable-kernel-install
container system status
```

`--enable-kernel-install` avoids the interactive kernel prompt; it is a no-op when the kernel is already installed. If the service starts without a kernel, install the recommended one explicitly and retry:

```sh
container system kernel set --recommended
container system status
```

Do not substitute containerization's minimal kernel if a custom kernel is offered. That minimal configuration does not enable Landlock. Use the recommended Kata kernel.

A healthy status reports the client and server versions, `host.architecture` of `arm64`, and `status: running`. The table or `--format json` output is suitable evidence for the task.

## Probe the guest

The image has no host mounts and receives no credentials. The first run downloads the image and may download the kernel/init image if the service has not done so already.

```sh
set -euo pipefail

container run --rm -i --platform linux/arm64 \
  python:3.12-slim python3 - <<'PY'
import ctypes
import os
import sys

libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
abi = libc.syscall(444, None, 0, 1)

uname = os.uname()
print(f"kernel={uname.release} arch={uname.machine} landlock_abi={abi}")

if abi < 0:
    print(f"landlock_create_ruleset failed: {os.strerror(ctypes.get_errno())}", file=sys.stderr)
    sys.exit(1)

if abi < 5:
    print("Landlock ABI 5 or newer is required", file=sys.stderr)
    sys.exit(1)

print("PASS: guest kernel supports Landlock ABI 5 or newer")
PY
```

Expected shape:

```text
kernel=6.18.56-... arch=aarch64 landlock_abi=7
PASS: guest kernel supports Landlock ABI 5 or newer
```

Verified on 2026-12-02 with `container` 1.7.1 on macOS 27.2.1 (arm64), Cake `59960b2`, and a read-only grant for the app root:

```text
kernel=6.18.56 arch=aarch64 landlock_abi=7
PASS: guest kernel supports Landlock ABI 5 or newer
```

The guest also passed `printf x >/dev/null` and a Git pager/PTY check. These are guest-level checks; the full Cake Landlock matrix is in [Run the Linux matrix](#run-the-linux-matrix).

The command exits 0 only when the syscall succeeds and reports ABI 5 or newer. Record the exact kernel string and ABI with the date and the Cake commit under test; do not replace them with the expected values.

## Run the Linux matrix

The `linux/amd64` guest is not a substitute: in 1.7.1 it boots the same 6.18.56 kernel but reports `landlock_abi=-1` (`ENOSYS`). Use `--platform linux/arm64`. The published Linux release is amd64; when testing fixes that are only on `master`, build that checkout in the arm64 guest.

Create a writable home and work directory, mount the checkout read-only, and start an arm64 guest:

```sh
mkdir -p /tmp/cake-matrix/home /tmp/cake-matrix/work
container run -d --name cake-matrix --platform linux/arm64 \
  -c 8 -m 8G \
  -v "$PWD":/src:ro \
  -v /tmp/cake-matrix/home:/root \
  -v /tmp/cake-matrix/work:/work \
  -w /work ubuntu:24.04 sleep infinity
```

Install `build-essential`, `cmake`, `perl`, `pkg-config`, `git`, `openssh-client`, `util-linux`, and `python3`, then Rust 1.99.1 with rustup. Build outside the read-only source mount:

```sh
container exec -w /src -e HOME=/root -e CARGO_TARGET_DIR=/tmp/cake-target \
  cake-matrix bash -lc '. "$HOME/.cargo/env" && cargo build --release --locked'
container exec -w /work -e HOME=/root cake-matrix \
  install -m 755 /tmp/cake-target/release/cake /usr/local/bin/cake
```

Give the guest a `~/.config/cake/settings.toml` and the provider variable named by its `api_key_env`; do not bake credentials into the image. Run the ten-command matrix in [CI Runner Images](ci-runner-images.md) from the guest's Cake Bash tool. `--no-gate` bypasses command policy only; keep the default `workspace-write` sandbox so Landlock enforces the grants.

## Record the evidence

Keep the output with the task or PR that required the Linux check:

```sh
mkdir -p /tmp/apple-container-landlock
date -u +%Y-%m-%dT%H:%M:%SZ | tee /tmp/apple-container-landlock/summary.txt
container --version | tee -a /tmp/apple-container-landlock/summary.txt
container system status --format json | tee -a /tmp/apple-container-landlock/summary.txt
```

Run the probe again with output captured if the terminal scrollback is not sufficient:

```sh
set -euo pipefail
mkdir -p /tmp/apple-container-landlock
container run --rm -i --platform linux/arm64 \
  python:3.12-slim python3 - <<'PY' 2>&1 | tee /tmp/apple-container-landlock/probe.txt
import ctypes
import os
import sys

libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
abi = libc.syscall(444, None, 0, 1)
uname = os.uname()
print(f"kernel={uname.release} arch={uname.machine} landlock_abi={abi}")
if abi < 5:
    print(os.strerror(ctypes.get_errno()) if abi < 0 else "ABI < 5", file=sys.stderr)
    sys.exit(1)
print("PASS: guest kernel supports Landlock ABI 5 or newer")
PY
```

If `pipefail` is set, a failing probe still fails the pipeline. Without `pipefail`, check both the displayed result and the exit status rather than trusting `tee`.

## Troubleshooting

  | Symptom                                                                                                                              | Meaning                                                          | Action                                                                                                                                       |
  | ------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
  | `container: command not found`                                                                                                       | The CLI is not installed, or the shell has a stale command cache | Install with the signed package, then `hash -r`.                                                                                             |
  | `container system status` reports the service is not running                                                                         | The user service has not started                                 | Run `container system start --enable-kernel-install`.                                                                                        |
  | `Error: content at path .../com.apple.container/content/blobs/...` or `Operation not permitted` on the application-support directory | Cake's macOS sandbox is denying the app root                     | Add the app root to `[sandbox].read_only`, or rerun from an ordinary Terminal outside Cake.                                                  |
  | ABI is `-1` with `Operation not permitted`                                                                                           | Landlock was filtered or denied                                  | In 1.7.1 this should not happen. Record the output and check that no seccomp profile or custom runtime is in use; do not add `--privileged`. |
  | ABI is `-1` with `Function not implemented`                                                                                          | The guest kernel is too old or Landlock is disabled              | Run `container system kernel set --recommended`, restart the service, and retry.                                                             |
  | ABI is between 1 and 4                                                                                                               | The guest kernel predates the required Landlock ABI              | Replace the custom kernel with the recommended kernel and retry.                                                                             |
  | `unknown option: --security-opt` or `--privileged`                                                                                   | A Docker/Podman flag was copied into the command                 | Remove it. Apple `container` does not support those options.                                                                                 |
  | The first run pauses while fetching                                                                                                  | Kernel, init image, and test image are downloading               | Wait for the fetch to finish; rerun only if it fails.                                                                                        |
  | `container system start` or the installer fails on macOS 27                                                                          | The release documents macOS 26; 27 is newer and unverified here  | Record the exact error; use a Linux runner or Podman for the check until a release covers the host.                                          |

## Optional cleanup

Stop the service when finished:

```sh
container system stop
```

To remove the CLI and its data, run the installer's uninstaller with administrator rights:

```sh
sudo /usr/local/bin/uninstall-container.sh -d
```

Use `-k` instead of `-d` to keep the data directory. Uninstalling is not required to repeat the probe; leaving the service installed makes later runs faster.

## What to record for task 192

- Output of `container --version` and `container system status --format json`.
- Guest `kernel=...`, `arch=...`, and `landlock_abi=...` from the probe.
- The Cake commit under test and the date.
- Whether the probe exited 0, and the exact failure if it did not.
- Whether the probe ran from an ordinary Terminal or from Cake with a read-only app-root grant; the full Linux matrix is separate.
