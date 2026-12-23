use crate::shared::{
    initramfs_cpio_shape_check, BUILD_ROOT_PATH as PATH, BUILD_ROOT_SH as SH, EROFS_MARKER,
    EROFS_PROBE_CONTENT, EROFS_PROBE_SENTINEL, USERLAND_MARKER,
};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

// kernel-probe-initramfs: the small userland td's KVM oracles boot
// linux-x86-64's bzImage with. `native-boot-kernel` and `native-boot-erofs`
// run it as it is; the installer, secret, peer and firmware guests use it as
// the base their own files are packed onto.
//
// It is not part of linux-x86-64, whose build must take nothing from td's own
// programs: a change to td-sh, td-init or td-util would rebuild the kernel.
//
// td-util's gen_init_cpio packs the newc cpio from a spec without mknod
// privilege: the `nod /dev/console` entry is written straight into the archive.
// td-sh, td-init and td-util are static, so the initramfs is self-contained.
pub fn recipe() -> Recipe {
    let shape = initramfs_cpio_shape_check("{out}/initramfs.cpio", "{in:td-util}/bin/td-util");
    let steps = vec![
        // The /init the kernel execs (rdinit=/init): a #! script that prints
        // the userland marker first, so a diskless boot needs nothing after
        // it. The initramfs has no per-applet symlinks, so every applet is
        // reached through its program; `echo` and `[` are td-sh builtins.
        //
        // With a virtio disk it mounts devtmpfs so /dev/vda appears, waits
        // for the asynchronous probe, mounts the disk as read-only erofs and
        // compares the sentinel's content, not its presence: a bad data block
        // must not pass. mount's stderr stays on the console, which the
        // oracle captures.
        Step::WriteFile {
            path: "{root}/initramfs/init".into(),
            content: format!(
                "#!/bin/sh\n\
                 echo {USERLAND_MARKER}\n\
                 /bin/td-util mkdir -p /mnt\n\
                 /bin/td-init mount -t devtmpfs dev /dev\n\
                 n=0\n\
                 while [ \"$n\" -lt 5 ] && ! [ -b /dev/vda ]; do /bin/td-util sleep 1; n=$((n+1)); done\n\
                 if [ -b /dev/vda ]; then \
                 if /bin/td-init mount -t erofs -o ro /dev/vda /mnt; then \
                 if [ \"$(/bin/td-util cat /mnt/{EROFS_PROBE_SENTINEL})\" = {EROFS_PROBE_CONTENT} ]; then echo {EROFS_MARKER}; fi; \
                 fi; \
                 fi\n\
                 exec /bin/td-init reboot -f\n"
            ),
            exec: true,
        },
        Step::WriteFile {
            path: "{root}/initramfs/spec".into(),
            content: "dir /dev 0755 0 0\n\
                      nod /dev/console 0600 0 0 c 5 1\n\
                      dir /bin 0755 0 0\n\
                      file /bin/td-sh {in:td-sh}/bin/td-sh 0755 0 0\n\
                      slink /bin/sh /bin/td-sh 0777 0 0\n\
                      file /bin/td-init {in:td-init}/bin/td-init 0755 0 0\n\
                      file /bin/td-util {in:td-util}/bin/td-util 0755 0 0\n\
                      file /init {root}/initramfs/init 0755 0 0\n"
                .into(),
            exec: false,
        },
        Step::MkDir {
            path: "{out}".into(),
        },
        // `-t 1` pins every entry's mtime: /init is written by this build, so
        // its own would differ between identical builds.
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                "'{in:td-util}/bin/td-util' gen_init_cpio -t 1 {root}/initramfs/spec > '{out}/initramfs.cpio'",
            ],
        )
        .env("PATH", PATH),
        // A header check would pass a truncated archive; this walks it and
        // names each member the oracles need.
        Step::run("{out}", &[SH, "-c", &shape]).env("PATH", PATH),
    ];

    Recipe::mesboot("kernel-probe-initramfs", "0.1")
        .build_root()
        .native_inputs(&["td-sh", "td-init", "td-util"])
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            "exec \"${TD_RECIPE_EVAL:-$PWD/target/release/td-recipe-eval}\" check-run kernel-probe-initramfs 1\n",
        )
        .with_runner(CheckRunner::BuildOnly)])
}
