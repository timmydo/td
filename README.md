# td

td is an immutable, Rust-first Linux distribution with its own system tools,
Wayland desktop and applications. The system is defined by Rust recipes in
this repository, from pinned build inputs to the bootable image.

## Design philosophy

- **Make the system inspectable.** Recipes declare their inputs and build
  in isolation. The target build uses a pinned Debian build root and upstream
  Rust toolchain. Debian glibc and libgcc are imported; ambient host tools
  and libraries stay outside the target build.
- **Keep the system separate from your data.** The root filesystem is
  read-only. Updates replace complete deployments and retain the previous
  version for rollback, while user files and writable state persist.
- **Build with Rust and keep dependencies small.** td develops its own
  system tools, UI toolkit and desktop applications. The static `td-util`
  executable supplies the core command-line tools.
  Shared code lives in local crates; external dependencies are reviewed
  explicitly.
- **Keep local builds possible.** The recipe graph travels in Git, so you
  can build and customize the system yourself. Signed image updates are
  also supported with a configured publisher policy.

The [repository principles](AGENTS.md#principles) and
[build and trust model](TRUST.md) describe these choices
in detail.

## Get started

### Install td

Download a prebuilt installation ISO from [tdlinux.org](https://www.tdlinux.org/).

The installation ISO boots into a graphical installer and installs the
system offline onto a chosen disk. Installation erases that disk.
The installer is validated on x86-64 UEFI under td-vmm; real-hardware
validation is still in progress.

To clone and build the ISO yourself, use an x86-64 Linux host with
unprivileged user namespaces enabled, Rust 1.95 or newer (`cargo` and
`rustc`), a C compiler and network access:

```sh
git clone https://github.com/timmydo/td.git
cd td
./build-iso
```

The image is written to `dist/td-install-x86-64.iso`. A first system build
can take hours. With read-write access to `/dev/kvm`, `./start` builds and boots
a disposable td-vmm session in your terminal and opens a window on Wayland
when available. Try the installer with `./test-iso dist/td-install-x86-64.iso`
on Wayland. Both guests can reach host loopback and the local network.
See the [installer documentation](td-install/INSTALLER.md)
for installation details.

### Try the applications on another distro

You can run td's editor, terminal, mail client and other desktop programs
on an existing Linux Wayland desktop. You need Rust 1.95 or newer
(`cargo` and `rustc`), a C compiler and network access for the initial
build and font download.

```sh
git clone https://github.com/timmydo/td.git
cd td
./install-fonts
./install-apps
```

Applications are installed into `~/.local/bin`; add it to your `PATH` if
needed, then run `td-editor`, `td-term` or another installed program.
Run `td-video FILE` to play [local video](td-video/DESIGN.md) in
VP8 WebM, Matroska (VP8 or Motion JPEG), VP8 IVF, Motion JPEG AVI
or YUV4MPEG2 format. AVI and Matroska support 16-bit PCM sound.
The `td-ssh` client and `td-ssh-keygen` key tool run in a terminal on
x86-64 Linux. Connect with `td-ssh user@host`. If your OpenSSH config
uses directives such as `Include` or `Match`, use `td-ssh -F FILE user@host`
with a td-compatible config, or `td-ssh -F none user@host` to skip config files.
Run `./install-apps` again after pulling updates. These host builds run
as your user; td-agent's tools additionally require unprivileged user
namespaces. See [applications and confinement](APPLICATIONS.md) for
runtime details.

## Explore further

- [Applications and confinement](APPLICATIONS.md)
- [Desktop compositor](td-compositor/README.md) and [UI toolkit](td-ui/DESIGN.md)
- [Development and contribution workflow](DEVELOPMENT.md)

## License

MIT. See [LICENSE](LICENSE). Third-party material keeps its own license;
[THIRD-PARTY.md](THIRD-PARTY.md) lists it.
