# Idle power on x86-64

Use the [resolved kernel configuration](recipes/src/recipes/linux-x86-64.config)
when reviewing [recipe choices](recipes/src/recipes/linux-x86-64.rs).
The recipe starts with `allnoconfig`, so upstream defaults can be absent
even when the machine has all its drivers.

## Configuration audit

| Area | td choice and remaining checks |
| --- | --- |
| Scheduler tick | `NO_HZ_IDLE` allows an idle CPU to stop the periodic tick. Keep 250 Hz under load. Full adaptive ticks on designated busy CPUs have no current desktop use case. |
| Timer precision | `HIGH_RES_TIMERS` allows short deadlines between scheduler ticks. The lock also enables one-shot ticks, deferred hrtimer rearming and scheduler hrtick support. Verify the running clock source and wake cadence. |
| CPU idle | `CPU_IDLE` selects the menu governor in this configuration. ACPI processor idle and Intel idle are built in. Haltpoll remains available for guests. TEO is an alternative for comparison if measured residency warrants a change. |
| CPU frequency | Intel and AMD P-state drivers, ACPI CPPC and schedutil are present. The legacy `X86_ACPI_CPUFREQ` fallback is absent. Check older machines for a scaling driver before deciding whether to add it. |
| Platform sleep | Suspend, the freezer, AMD PMC and ACPI power, battery, button, thermal and fan support are present. Firmware determines available sleep states. Test suspend separately from display blanking. |
| Device power | PCIe ASPM follows firmware defaults. USB has a two-second autosuspend delay. Per-device runtime policy, active audio streams, display links and device interrupts can still prevent deep idle. Check actual runtime status before changing policy. |
| Audio | `SND_HDA_POWER_SAVE_DEFAULT=0` disables automatic HDA power saving at boot. The T14s opts in at runtime. Its microphone controller (ACP 6.3) enables its own runtime suspend, a few seconds after a recording closes it. Check both open PCM handles and runtime suspend residency. |
| Workqueues | `WQ_POWER_EFFICIENT_DEFAULT` is off. Measure CPU placement and latency before changing where eligible kernel work runs. |
| Profiling | The [profiler](td-profiler/DESIGN.md) samples at 19 Hz per online CPU on the T14s Gen 4 AMD type 21F9, 99 Hz elsewhere. Check timer interrupts separately from collector scheduling. |

The [upstream x86-64 defaults](https://github.com/torvalds/linux/blob/master/arch/x86/configs/x86_64_defconfig)
request tickless operation and high-resolution timers.
[openSUSE](https://github.com/openSUSE/kernel-source/blob/master/config/x86_64/default)
and [Void](https://github.com/void-linux/void-packages/blob/master/srcpkgs/linux6.12/files/x86_64-dotconfig)
build full adaptive tick support. The [Linux timer guide](https://docs.kernel.org/timers/no_hz.html)
explains why idle tick suppression is sufficient for a general desktop.
The [idle governor guide](https://docs.kernel.org/admin-guide/pm/cpuidle.html)
describes how idle state selection and tick suppression interact.

## T14s power policy

The Lenovo ThinkPad T14s Gen 4 machine type 21F9 opts in through
`td-power`'s read-only DMI check. Other machines keep their defaults.
On this model only, the desktop's root `td-seatd watch` runs one
independent worker. It has no command channel, caller-supplied paths
or persistent state. Errors leave the seat running.

The worker checks `/sys/class/power_supply/AC/online` at startup and
every ten seconds. On a change and once a minute it checks up to 16
`/sys/devices/system/cpu/cpufreq/policyN` directories. Absent policies are skipped.
Failures retry at the next tick. Only an
`amd-pstate-epp` policy already using one of the two managed values
can change. Its `energy_performance_preference` becomes
`balance_power` on battery or `balance_performance` on AC. An unknown
supply leaves the policies alone. The scaling governor and the platform
profile are never written. Check all policies after unplug, replug
and resume. Compare frame delivery and interactive latency on battery.

At startup the same worker changes a disabled
`/sys/module/snd_hda_intel/parameters/power_save` to ten seconds,
preserving existing nonzero timeouts. [Audio](applications/audio.md)
releases the idle Realtek playback PCM after five seconds. Verify the
closed PCM and rising runtime suspended time separately.

At startup and once a minute the worker allows
[USB autosuspend](https://docs.kernel.org/driver-api/usb/power-management.html)
only for the fixed camera on `3-1` (`5986:118c`) and fingerprint
reader on `1-5` (`27c6:6594`). Each port, ID pair, `removable=fixed`
and the measured 2000 ms delay must match before `power/control`
can change from `on` to `auto`. The delay and wake settings stay
unchanged. Verify runtime suspend, resume and device availability.
Check that a connected external USB key keeps its existing policy.

## Follow-up checks

With tickless idle on `60cac11f5` the T14s still saw about 1,880 local
timer interrupts per second with the screen asleep. At 99 Hz, 16
software CPU clocks request 1,584 expirations per second. At 19 Hz they
request 304. Expirations may share an interrupt. Compare actual counts,
idle state duration and battery drain under matching conditions. Check
the configured rate and coverage in a full capture before comparing
sample counts. Use `--rate-hz 99` for a focused high-detail run.

On the T14s at `5ac1e9383`, `amd-pstate-epp` and `acpi_idle` were
active with the ladder governor. Both HDA controllers reported active
across two snapshots. The Realtek playback PCM was in `PREPARED` under
`td-audio` and its controller reported zero runtime suspended time.
This identifies a device to measure, without establishing a wattage cost.

1. Compare `/proc/asound/card*/pcm*/sub*/status` to each card's
   `runtime_status` and `runtime_suspended_time` under
   `/sys/class/sound/card*/device/power/` after
   playback ends. Isolate the held PCM from the
   [HDA timeout](https://docs.kernel.org/sound/designs/powersave.html)
   in separate trials. Check first sound, clicks, headset insertion,
   HDMI playback and resume with the timeout enabled.
2. If idle CPUs still wake frequently, compare the default with
   [power-efficient workqueues](https://github.com/torvalds/linux/blob/master/kernel/power/Kconfig)
   in isolation. Check input latency and video frame delivery too.
3. On Intel systems with poor suspend residency, check whether the
   [Intel PMC driver](https://github.com/torvalds/linux/blob/master/drivers/platform/x86/intel/pmc/Kconfig)
   supports the chipset. It is absent here. On machines lacking a
   scaling driver, check firmware support for
   [ACPI P-states](https://github.com/torvalds/linux/blob/master/drivers/cpufreq/Kconfig.x86).

## Compare deployments

Use the same machine, AC or battery state, brightness, display sleep
setting and workload. Record `BUILD_ID` from `/etc/os-release` and
the online CPU list. Let startup finish and close all windows.
Take two snapshots several minutes apart, without a fast monitoring
loop. Repeat with the display asleep and after wake.

- Read the current driver and governor under
  `/sys/devices/system/cpu/cpuidle`, the per-CPU `cpuidle/state*/time`
  and `usage` deltas, and the scaling driver and policy under
  `/sys/devices/system/cpu/cpufreq/policy*/`.
- Compare the local timer row of `/proc/interrupts` per CPU per second.
  Interrupts can still come from timers, including profiling, and devices.
- For each thread present throughout the interval, subtract the first
  `/proc/PID/task/TID/schedstat` reading from the second. Sum runtime
  deltas (field 1, nanoseconds) and scheduling count deltas (field 3)
  separately, counting each thread once. Divide total runtime by elapsed
  nanoseconds for CPU use in units of one core. Check CPU and I/O pressure
  separately.
  [Load average](https://github.com/torvalds/linux/blob/master/kernel/sched/loadavg.c)
  samples runnable and uninterruptible tasks. Periodic waits can line up
  with those samples even when the tasks consume very little CPU time.
- Compare energy discharged over a longer battery interval when available.
  Verify capture continuity and loss counters, pointer responsiveness,
  audio, video playback, and suspend and resume on each deployment.
