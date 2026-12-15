# td-vmm-viewer

This host program opens a Wayland window on an already running td-vmm.
It needs the three private sockets described in `td-vmm/DESIGN.md`.
Build it with

```sh
cargo build --frozen --release --manifest-path td-vmm-viewer/Cargo.toml
```

Give the monitor `--screen "$dir/screen" --keyboard "$dir/keys"
--pointer "$dir/tablet"`, where `dir` is an absolute path to a private
mode-0700 directory. Once the three sockets exist, run

```sh
td-vmm-viewer/target/release/td-vmm-viewer "$dir/screen" "$dir/keys" "$dir/tablet"
```

The launcher owns the guest and the directory. Closing the window
detaches. Removing or closing the screen listener ends the viewer.
The manager supplies the instance name in `TD_VM_INSTANCE` to label
the window. It retains a separate viewer lock on the viewer's stdin
so a second Open cannot attach a competing input source.
All three sockets must belong to that guest. Use one input source at
a time. Root and the current user are trusted namespace writers.

## Interactive sessions

The checkout commands build both host programs in a fresh directory
under `target/`. After staging the guest files they release the build
lock. They invoke `td-vmm-viewer --launch MODE TD-VMM ARGS...` with
the checkout-built monitor and trusted boot arguments. The launcher
creates a private directory under `/tmp` to keep socket paths short.
It adds the display, keyboard and tablet to every guest, waits up to
30 seconds for the sockets and runs the window in a separate process.
A monitor exit ends the session. On return the launcher stops and
reaps any remaining children before removing the sockets.

- `serial` serves `./start`. The Wayland window is optional. Closing it
  leaves the serial console running. The monitor sends COM1 output to
  stdout. After spawning its children, the launcher puts the terminal
  in raw mode with td-pty's relay guard. It queues up to 64 KiB in datagrams
  of at most 4096 bytes and reports dropped input if the queue fills.
  Ctrl-A X cuts
  power, and Ctrl-A Ctrl-A sends a literal Ctrl-A. To shut down normally
  type `exit` at the guest shell or press Ctrl-D.
- `window` serves `./test-iso`. It requires Wayland. Closing the window
  ends this boot, and the evaluator retains the terminal for its
  disk-boot prompt. Serial output goes to the boot's private log.

## Display

The capture thread checks the screen socket on every connection and
stops at a change of device or inode. It takes at most one capture
at a time with a two-second connect and read deadline and waits 40 ms
between captures. The reader accepts the monitor's exact P6 header,
up to 2048 columns and 1,048,576 pixels, and requires EOF after the
RGB bytes. Empty EOF is the firmware's unavailable mode. It blanks
the window until scanout resumes.

Two fixed buffers and their handoff share a 7 MiB allowance. Under
a mutex the reader swaps in the latest complete changed image and wakes
the Wayland loop. td-ui owns the window and its separate raster and
presentation storage. The picture is centered and scaled to fit, with
black bars outside it. Each output pixel samples the nearest source
pixel, including both edges when the drawn axis has at least two pixels.

## Input

Connected datagram sockets carry physical AT keyboard and absolute
tablet input. New presses require a displayed image. Keys use evdev
positions, including modifiers and the extended navigation keys.
The guest chooses its layout. Repeat uses the host keymap and timing.
Shortcuts intercepted by the host compositor stay on the host.
There is no clipboard exchange or input grab.

The tablet maps clicks through the displayed image's sampling transform.
It forwards left and right buttons and up to eight vertical wheel steps
per frame. A release outside the picture uses the last position.
Pointer leave releases buttons. Keyboard focus loss, display loss
and window shutdown release forwarded keys and buttons while the
sockets are writable. A failed input send during the session
ends the viewer with an error. Final releases are best effort on
devices that have not already failed.
