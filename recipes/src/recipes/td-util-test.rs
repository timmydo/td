use crate::shared::{
    build_root_link_map_check, build_root_static_cc, unpack_into, LinkedLibc,
    BUILD_ROOT_PATH as PATH, BUILD_ROOT_SH as SH,
};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

// td-util-test: build-shape AND behavioural validation of the diagnostics multicall.
//
// Per repo policy that recipes test their output, this asserts the shipped
// td-util binary is the self-contained STATIC ELF its slot requires, re-proving
// with an independent readelf walk what the producer's `assert_static`
// fail-closes on:
//   1. ELF64 x86-64 *executable* (readelf: class ELF64, machine x86-64, type
//      EXEC) — EXEC (not DYN) is the non-PIE static shape,
//   2. NO PT_INTERP program header,
//   3. NO dynamic NEEDED entry — an EMPTY runtime closure.
//
// It then EXERCISES the applets. Unlike td-sh's exit-0 smoke, td-util has real
// observable output, so the behavioural legs assert it: multicall dispatch works
// through both entry forms (argv[0] basename and `td-util <applet>`), the applet
// roster matches, and the documented exit codes hold. The /proc-backed applets
// are gated on /proc actually being mounted in the sandbox so this recipe stays
// green wherever it runs; the boot oracle is what exercises them on the image.
//
// The steps run in the Debian build root under its bash with PATH the root's
// /usr/bin alone: no tool on PATH is td-util's, so no assertion about
// td-util is graded by td-util. The subject is always
// invoked by its store path, and a byte comparison is the shell's. The format
// crossings take oracles td did not write: zlib's own minigzip, compiled here
// by the root's gcc from zlib's source against zlib-x86-64's libz.a (its link
// map proves libz.a, libc.a and libgcc.a are td's), the root's GNU gzip, and
// a newc archive GNU cpio 2.15 wrote.
const MINIGZIP_INPUTS: &[&str] = &["gcc-runtime", "zlib-x86-64"];

pub fn recipe() -> Recipe {
    let bin = "{in:td-util}/bin/td-util";
    let readelf = "/usr/bin/readelf";
    let zlib = "{in:zlib-x86-64}";
    let mut steps = Vec::new();

    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "h=$('{readelf}' -h '{bin}' 2>/dev/null) || {{ echo 'readelf -h failed on td-util' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -i 'class:'   | grep -qi 'ELF64'  || {{ echo 'td-util is not ELF64' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -i 'machine:' | grep -qi 'x86-64' || {{ echo 'td-util is not x86-64' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -qE 'Type:[[:space:]]+EXEC([[:space:]]|$)' || {{ echo 'td-util is not a static ET_EXEC — a DYN/PIE (Type: DYN, whose parenthetical also says Executable) would need runtime relocation' >&2; exit 1; }}"
                ),
            ],
        )
        .env("PATH", PATH),
    );
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "lout=$('{readelf}' -l '{bin}' 2>/dev/null) || {{ echo 'readelf -l failed on td-util (cannot verify absence of PT_INTERP)' >&2; exit 1; }}; \
                     if printf '%s\\n' \"$lout\" | grep -qi 'INTERP'; then echo 'td-util carries a PT_INTERP program header — it is not static' >&2; exit 1; fi"
                ),
            ],
        )
        .env("PATH", PATH),
    );
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "dout=$('{readelf}' -d '{bin}' 2>/dev/null) || {{ echo 'readelf -d failed on td-util (cannot verify absence of dynamic NEEDED)' >&2; exit 1; }}; \
                     if printf '%s\\n' \"$dout\" | grep -qi 'NEEDED'; then echo 'td-util has a dynamic NEEDED entry — its runtime closure is not empty' >&2; exit 1; fi"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    // Applet roster: the /bin symlink farm this multicall will back is generated
    // from `--list`, so a dropped or renamed applet must red here rather than
    // strand a dead /bin symlink on the image. Then sha256sum: FIPS 180-4's
    // "abc" on standard input, a line it writes that the build root's
    // coreutils accepts, and one coreutils writes that it accepts in turn.
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "l=$('{bin}' --list) || {{ echo 'td-util --list failed' >&2; exit 1; }}; \
                     for a in basename cat chmod chown clear cmp cp cpio cut date dd df diff dirname dmesg du echo env expr false flock fold free gen_init_cpio gunzip gzip head hwcheck id install kill less link ln ls mkdir mkfifo mknod mktemp mv od printenv printf ps pwd readlink reset rm rmdir seq sha256sum sha512sum sleep sort stat sync tail tar tee test timeout touch tr true tty uname uniq unlink wc which whoami yes zcat; do \
                         printf '%s\\n' \"$l\" | grep -q -x -F \"$a\" || {{ echo \"td-util does not serve applet '$a'\" >&2; exit 1; }}; \
                     done; \
                     n=$(printf '%s\\n' \"$l\" | wc -l); \
                     [ \"$n\" -eq 75 ] || {{ echo \"td-util serves $n applets, expected exactly 75 — update this check deliberately when adding one\" >&2; exit 1; }}; \
                     exec 9>lock || exit 1; '{bin}' flock -n 9 || exit 1; \
                     rc=0; '{bin}' flock -n lock /usr/bin/true || rc=$?; [ \"$rc\" -eq 1 ] || exit 1; \
                     exec 9>&- || exit 1; '{bin}' flock -n lock /usr/bin/true || exit 1; \
                     d=$(printf abc | '{bin}' sha256sum) || {{ echo 'td-util sha256sum failed' >&2; exit 1; }}; \
                     [ \"$d\" = 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  -' ] || {{ echo \"sha256sum of abc printed '$d'\" >&2; exit 1; }}; \
                     d=$(printf abc | '{bin}' sha512sum) || exit 1; \
                     [ \"$d\" = 'ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f  -' ] || exit 1; \
                     printf abc > sha-a; \
                     '{bin}' sha256sum sha-a > sha-td.list && /usr/bin/sha256sum -c --status sha-td.list || {{ echo 'coreutils sha256sum refused the td-util line' >&2; exit 1; }}; \
                     /usr/bin/sha256sum sha-a > sha-gnu.list && '{bin}' sha256sum -c --status sha-gnu.list || {{ echo 'td-util sha256sum refused the coreutils line' >&2; exit 1; }}; \
                     printf abd > sha-a; \
                     if '{bin}' sha256sum -c --status sha-gnu.list; then echo 'td-util sha256sum passed a changed file' >&2; exit 1; fi"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    // hwcheck over a fixture sysfs: an unbound disk controller is named, and a
    // report exits 0 whatever it finds.
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "d='{{root}}/hw/bus/pci/devices/0000:04:00.0'; mkdir -p \"$d\" && \
                     printf '0x010802\\n' > \"$d/class\" && printf '0x144d\\n' > \"$d/vendor\" && \
                     printf '0xa80a\\n' > \"$d/device\" && \
                     printf 'pci:v0000144Dd0000A80Asv*sd*bc01sc08i02\\n' > \"$d/modalias\" && \
                     o=$('{bin}' hwcheck --sys '{{root}}/hw') || {{ echo 'hwcheck failed' >&2; exit 1; }}; \
                     printf '%s\\n' \"$o\" | grep -qxF 'pci 0000:04:00.0 144d:a80a storage: NO DRIVER' || \
                     {{ echo \"hwcheck did not name the unbound controller: $o\" >&2; exit 1; }}"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    // Dispatch through BOTH entry forms, plus the documented exit codes. `which`
    // is the hermetic applet (no /proc), so it carries the behavioural assertion:
    // resolving td-util's own directory must yield td-util's own path.
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "p='{{in:td-util}}/bin'; \
                     out=$(PATH=\"$p\" '{bin}' which td-util) || {{ echo 'td-util which td-util failed' >&2; exit 1; }}; \
                     [ \"$out\" = \"$p/td-util\" ] || {{ echo \"which resolved '$out', expected '$p/td-util'\" >&2; exit 1; }}; \
                     PATH=\"$p\" '{bin}' which no-such-command-xyz >/dev/null 2>&1; \
                     [ $? -eq 1 ] || {{ echo 'which must exit 1 when a name does not resolve' >&2; exit 1; }}; \
                     '{bin}' no-such-applet >/dev/null 2>&1; \
                     [ $? -eq 2 ] || {{ echo 'td-util must exit 2 on an unknown applet (usage error)' >&2; exit 1; }}; \
                     '{bin}' clear >/dev/null || {{ echo 'td-util clear failed' >&2; exit 1; }}; \
                     '{bin}' reset --help >/dev/null || {{ echo 'td-util reset --help failed' >&2; exit 1; }}; \
                     '{bin}' reset xterm >/dev/null 2>&1; \
                     [ $? -eq 2 ] || {{ echo 'reset must refuse an operand as a usage error' >&2; exit 1; }}; \
                     d='{{root}}/argv0'; mkdir -p \"$d\"; \
                     ln -sf '{bin}' \"$d/which\" || {{ echo 'could not build the argv[0] symlink' >&2; exit 1; }}; \
                     ln -sf '{bin}' \"$d/clear\" || {{ echo 'could not build the argv[0] symlink' >&2; exit 1; }}; \
                     out=$(PATH=\"$p\" \"$d/which\" td-util) || {{ echo 'argv[0] dispatch: /bin/which -> td-util failed — this is the form the shipped symlink farm uses' >&2; exit 1; }}; \
                     [ \"$out\" = \"$p/td-util\" ] || {{ echo \"argv[0] dispatch resolved '$out', expected '$p/td-util'\" >&2; exit 1; }}; \
                     \"$d/clear\" >/dev/null || {{ echo 'argv[0] dispatch: /bin/clear -> td-util failed' >&2; exit 1; }}; \
                     ln -sf '{bin}' \"$d/true\" || exit 1; \
                     check_true() {{ \
                         \"$@\" >true-out 2>&1 && [ ! -s true-out ] && \
                         \"$@\" --unknown >true-out 2>&1 && [ ! -s true-out ] && \
                         \"$@\" \"$(printf '\\377')\" >true-out 2>&1 && [ ! -s true-out ] && \
                         \"$@\" --help extra >true-out 2>&1 && [ ! -s true-out ] && \
                         \"$@\" --version extra >true-out 2>&1 && [ ! -s true-out ] && \
                         help=$(\"$@\" --help) && [ \"$help\" = \"$(printf 'Usage: true [ARG...]\\nExit with status zero.')\" ] && \
                         version=$(\"$@\" --version) && [ \"$version\" = 'true (td-util) 0.1.0' ]; \
                     }}; \
                     check_true '{bin}' true || {{ echo 'td-util true failed' >&2; exit 1; }}; \
                     check_true \"$d/true\" || {{ echo 'argv[0] dispatch: /bin/true failed' >&2; exit 1; }}; \
                     ln -sf '{bin}' \"$d/false\" || exit 1; \
                     check_false() {{ \
                         rc=0; \"$@\" >false-out 2>&1 || rc=$?; \
                         [ \"$rc\" -eq 1 ] && [ ! -s false-out ]; \
                     }}; \
                     check_false '{bin}' false || {{ echo 'td-util false failed' >&2; exit 1; }}; \
                     check_false \"$d/false\" || {{ echo 'argv[0] dispatch: /bin/false failed' >&2; exit 1; }}; \
                     check_false \"$d/false\" -c true || exit 1; \
                     check_false \"$d/false\" --help extra || exit 1; \
                     ln -s '{bin}' \"$d/link\" && printf td > link-source && \
                     \"$d/link\" link-source link-dest && [ link-source -ef link-dest ] || exit 1; \
                     '{bin}' link link-source link-dest 2>/dev/null && exit 1; \
                     ln -s '{bin}' \"$d/unlink\" && \"$d/unlink\" link-dest && [ ! -e link-dest ] && [ -f link-source ] || exit 1; \
                     test \"$('{bin}' basename /dir/name.rs .rs)\" = name || exit 1; \
                     test \"$('{bin}' dirname a//b/c///)\" = a//b || exit 1; \
                     test \"$('{bin}' pwd -P)\" = \"$(pwd -P)\" || exit 1; \
                     test \"$(TD_NAME=value '{bin}' printenv TD_NAME)\" = value || exit 1; \
                     test \"$('{bin}' env -i TD_NAME=value '{bin}' printenv TD_NAME)\" = value || exit 1; \
                     test \"$('{bin}' yes sample | head -n 1)\" = sample || exit 1; \
                     test \"$(printf 'top\\nbottom\\n' | '{bin}' head -n 1)\" = top || exit 1; \
                     test \"$(printf 'top\\nbottom\\n' | '{bin}' tail -n 1)\" = bottom || exit 1; \
                     test \"$(printf abc | '{bin}' wc -c)\" = 3 || exit 1; \
                     test \"$(printf td | '{bin}' tee td-tee)\" = td && test \"$(cat td-tee)\" = td || exit 1; \
                     test \"$(printf 'a\\na\\n' | '{bin}' uniq)\" = a || exit 1; \
                     test \"$(printf a:b | '{bin}' cut -d: -f2)\" = b || exit 1; \
                     test \"$(printf abc | '{bin}' tr a z)\" = zbc || exit 1; \
                     test \"$(printf 'b\\na\\n' | '{bin}' sort)\" = \"$(printf 'a\\nb')\" || exit 1; \
                     test \"$(printf abcd | '{bin}' fold -b -w 2)\" = \"$(printf 'ab\\ncd')\" || exit 1; \
                     test \"$('{bin}' seq -s, 2)\" = 1,2 || exit 1; \
                     test \"$(printf abc | '{bin}' dd bs=1 count=2 status=none)\" = ab || exit 1; \
                     test \"$('{bin}' expr abc : 'a.*')\" = 3 || exit 1; \
                     '{bin}' sleep -- 0s 0m || exit 1; \
                     test \"$(printf ab | '{bin}' cat -)\" = ab || exit 1; \
                     test \"$('{bin}' printf '%04d' 7)\" = 0007 || exit 1; \
                     '{bin}' mkdir --parents -m 700 td-mkdir/sub && test -d td-mkdir/sub || exit 1; \
                     mkdir -p td-rmdir/sub && '{bin}' rmdir -p td-rmdir/sub && test ! -d td-rmdir || exit 1; \
                     mkdir td-rm && '{bin}' rm -d td-rm && test ! -d td-rm || exit 1; \
                     '{bin}' touch td-touch && test -f td-touch || exit 1; \
                     made=$('{bin}' mktemp -d td-dir.XXXXXX) && test -d \"$made\" || exit 1; \
                     ln -s raw-target td-readlink && test \"$('{bin}' readlink td-readlink)\" = raw-target || exit 1; \
                     mkdir td-mv && touch td-src && '{bin}' mv -f td-src td-mv && test -f td-mv/td-src || exit 1; \
                     touch td-ln && '{bin}' ln td-ln td-hard && test -f td-hard || exit 1; \
                     printf td > td-original && '{bin}' cp td-original td-duplicate && test \"$(cat td-duplicate)\" = td || exit 1; \
                     printf td > td-in && '{bin}' install -Dm 755 td-in td-install/sub && test -x td-install/sub || exit 1; \
                     touch td-mode && '{bin}' chmod u+x td-mode && test -x td-mode || exit 1; \
                     '{bin}' chown --help >/dev/null || exit 1; \
                     '{bin}' whoami --help >/dev/null || exit 1; \
                     '{bin}' id --help >/dev/null || exit 1; \
                     test \"$('{bin}' ls -d .)\" = . || exit 1; \
                     '{bin}' du -s . >/dev/null || exit 1; \
                     test \"$('{bin}' tty </dev/null)\" = 'not a tty' || exit 1; \
                     '{bin}' sync --file-system . || exit 1; \
                     touch td-data && '{bin}' sync -d td-data || exit 1; \
                     for units in --block-size=1 -k; do \
                       out=$('{bin}' df \"$units\" --output=avail -- .) || exit 1; \
                       set -- $out; test \"$#\" = 2 && test \"$1\" = Avail || exit 1; \
                       case \"$2\" in ''|*[!0-9]*) exit 1;; esac; \
                     done; \
                     test \"$('{bin}' stat -c '%s' /dev/null)\" = 0 || exit 1; \
                     '{bin}' mkfifo -m 600 td-pipe && test -p td-pipe || exit 1; \
                     (umask 077 && '{bin}' mknod -m 666 td-node p) && test -p td-node || exit 1; \
                     test \"$('{bin}' stat -c '%a' td-node)\" = 666 || exit 1; \
                     test \"$('{bin}' kill -l 15)\" = TERM || exit 1; \
                     '{bin}' timeout 2 '{bin}' true || exit 1; \
                     test \"$('{bin}' date -u -d @0 +%Y)\" = 1970 || exit 1; \
                     test \"$('{bin}' echo -n td)\" = td || exit 1; \
                     '{bin}' test -d / || {{ echo 'test -d / must exit 0 (true)' >&2; exit 1; }}; \
                     '{bin}' test -d /no-such-dir-xyz; \
                     [ $? -eq 1 ] || {{ echo 'test must exit 1 for false, not 2 — a boot script reads that as an error' >&2; exit 1; }}; \
                     '{bin}' test 1 -lt 5 || {{ echo 'test 1 -lt 5 must be true' >&2; exit 1; }}; \
                     '{bin}' test '' -lt 5 >/dev/null 2>&1; \
                     [ $? -eq 2 ] || {{ echo 'a non-numeric integer operand must be an error, not false: `while test \"$n\" -lt 5` with n unset would never end' >&2; exit 1; }}; \
                     for op in -r -w -x; do \
                       '{bin}' test \"$op\" / >/dev/null 2>&1; \
                       [ $? -eq 2 ] || {{ echo \"the SHIPPED binary must refuse $op: it is access(2), and a mode-bits answer reads root own bit on 0755 /var, passing a system that had failed\" >&2; exit 1; }}; \
                     done; \
                     '{bin}' test ' 1 ' -eq 1 || {{ echo 'surrounding blanks must parse: the live boot conditionals were written against a test that accepts them' >&2; exit 1; }}; \
                     i=1; while [ $i -le 100 ]; do echo $i; i=$((i+1)); done > '{{root}}/less-in'; \
                     out=$('{bin}' less '{{root}}/less-in' </dev/null) || {{ echo 'less failed on a file' >&2; exit 1; }}; \
                     [ \"$(printf '%s\\n' \"$out\" | wc -l)\" -eq 100 ] || {{ echo 'less must copy through UNPAGED when stdout is not a terminal — otherwise its prompts land in the data of every pipeline' >&2; exit 1; }}; \
                     printf '%s\\n' \"$out\" | grep -q -x -F 100 || {{ echo 'less dropped the last line of a non-terminal copy' >&2; exit 1; }}; \
                     '{bin}' less '{{root}}/less-in' </dev/null > '{{root}}/less-out' && '{bin}' cmp '{{root}}/less-in' '{{root}}/less-out' || {{ echo 'less must copy a pipe byte for byte: a prompt, a redraw or a colour reset in the data of a pipeline' >&2; exit 1; }}; \
                     '{bin}' less -FRX '{{root}}/less-in' </dev/null > '{{root}}/less-out' && '{bin}' cmp '{{root}}/less-in' '{{root}}/less-out' || {{ echo 'less must accept -FRX, which git asks of every pager it starts' >&2; exit 1; }}; \
                     LESS='-N -x4' '{bin}' less '{{root}}/less-in' </dev/null > '{{root}}/less-out' || {{ echo 'an option in LESS this less lacks must not stop it starting: LESS is the reader standing preference, written for a fuller less' >&2; exit 1; }}; \
                     '{bin}' less -N '{{root}}/less-in' >/dev/null 2>&1; \
                     [ $? -eq 2 ] || {{ echo 'less must refuse an option it cannot honour rather than silently ignoring it, and exit 2 for a usage error as the rest of this multicall does' >&2; exit 1; }}; \
                     '{bin}' printf 'a\\nb\\n' > '{{root}}/-N'; \
                     out=$(cd '{{root}}' && '{bin}' less -- -N </dev/null) || {{ echo 'less -- must page a file whose name looks like an option' >&2; exit 1; }}; \
                     [ \"$out\" = \"$(printf 'a\\nb')\" ] || {{ echo 'less -- consumed the wrong operand' >&2; exit 1; }}; \
                     (cd '{{root}}' && '{bin}' less -N </dev/null) >/dev/null 2>&1; \
                     [ $? -eq 2 ] || {{ echo 'without -- the same argument must still be refused as an option, or the leg above proves nothing' >&2; exit 1; }}; \
                     printf 'x\\000y\\n' > '{{root}}/less-bin'; \
                     '{bin}' less '{{root}}/less-bin' </dev/null | grep -q -a -- y || {{ echo 'less must pass NON-TEXT bytes through rather than refusing the file — a pager is pointed at logs' >&2; exit 1; }}; \
                     '{bin}' less '{{root}}/no-such-file' >/dev/null 2>&1; \
                     [ $? -eq 1 ] || {{ echo 'less must exit 1 on an unreadable operand' >&2; exit 1; }}; \
                     m='{{root}}/mv'; mkdir -p \"$m/a/inner\" \"$m/into\" \"$m/s1\" \"$m/s2\"; \
                     set -- $(ls -di \"$m/a\"); i=$1; \
                     [ -n \"$i\" ] || {{ echo 'ls -di printed no inode, so the rename checks below would compare nothing' >&2; exit 1; }}; \
                     '{bin}' mv \"$m/a\" \"$m/b\" || {{ echo 'td-util mv could not rename a directory' >&2; exit 1; }}; \
                     [ -d \"$m/b/inner\" ] && [ ! -e \"$m/a\" ] || {{ echo 'td-util mv reported success without renaming' >&2; exit 1; }}; \
                     set -- $(ls -di \"$m/b\"); [ \"$1\" = \"$i\" ] || {{ echo 'td-util mv gave the directory a new inode: it copied rather than renamed' >&2; exit 1; }}; \
                     '{bin}' mv \"$m/b\" \"$m/into\" || {{ echo 'td-util mv could not move into a directory' >&2; exit 1; }}; \
                     [ -d \"$m/into/b/inner\" ] && [ ! -e \"$m/b\" ] || {{ echo 'td-util mv did not move into the existing directory' >&2; exit 1; }}; \
                     set -- $(ls -di \"$m/into/b\"); [ \"$1\" = \"$i\" ] || {{ echo 'td-util mv copied into the directory rather than renaming' >&2; exit 1; }}; \
                     '{bin}' mv --unsupported \"$m/into/b\" \"$m/c\" >/dev/null 2>&1 && {{ echo 'td-util mv accepted an option it does not implement' >&2; exit 1; }}; \
                     '{bin}' mv \"$m/s1\" \"$m/s2\" \"$m/c\" >/dev/null 2>&1 && {{ echo 'td-util mv accepted multiple sources without a directory' >&2; exit 1; }}; \
                     '{bin}' mv \"$m/missing\" \"$m/c\" >/dev/null 2>&1 && {{ echo 'td-util mv succeeded on a missing source' >&2; exit 1; }}; \
                     [ -d \"$m/into/b\" ] && [ ! -e \"$m/c\" ] && [ -d \"$m/s1\" ] && [ -d \"$m/s2\" ] && [ ! -e \"$m/into/s1\" ] || {{ echo 'a refused td-util mv moved something' >&2; exit 1; }}"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    // The build-tool applets in the SHIPPED binary (opt-level=s, panic=abort,
    // which cargo's tests never build), each crossed with an independent
    // implementation: td gzip read by zlib's minigzip and by GNU gzip and the
    // reverse, and a GNU cpio newc archive read by td cpio. minigzip -d
    // copies a headerless stream through, so td gzip's output must also be a
    // whole gzip member's size, and every comparison keeps the final newline
    // with a sentinel.
    // The archive is GNU cpio 2.15's `-o -H newc --reproducible --owner=0:0`
    // output for t, t/a ("alpha"), t/s and t/s/b ("bravo"), transcribed byte
    // for byte as a printf format with the block padding after its trailer
    // trimmed. The other two build-tool applets are left to the crate's
    // process tests, which the in-sandbox cargo gate runs: their names are
    // the retired findutils words, which the ladder guard refuses in any Run
    // argv, so this text names them nowhere — the count of 31 above pins
    // that they are served.
    // The build root creates an independent ustar fixture; the realized target
    // binary extracts both its plain and gzip forms. Then the other way: the
    // target binary archives the source, and the build root's GNU tar extracts it.
    for dir in [
        "tar-source",
        "tar-plain",
        "tar-gzip",
        "tar-made",
        "tar-made-gzip",
    ] {
        steps.push(Step::MkDir {
            path: format!("{{root}}/{dir}"),
        });
    }
    steps.push(Step::WriteFile {
        path: "{root}/tar-source/data".into(),
        content: "archive fixture\n".into(),
        exec: false,
    });
    steps.push(
        Step::run("{root}", &["/usr/bin/chmod", "0755", "tar-source/data"]).env("PATH", PATH),
    );
    steps.push(
        Step::run(
            "{root}",
            &[
                "/usr/bin/tar",
                "--format=ustar",
                "-cf",
                "fixture.tar",
                "-C",
                "tar-source",
                "data",
            ],
        )
        .env("PATH", PATH),
    );
    steps.push(
        Step::run(
            "{root}",
            &[bin, "tar", "-xf", "fixture.tar", "-C", "tar-plain"],
        )
        .env("PATH", PATH),
    );
    steps.push(Step::run("{root}", &["/usr/bin/gzip", "fixture.tar"]).env("PATH", PATH));
    steps.push(
        Step::run(
            "{root}",
            &[bin, "tar", "-xzf", "fixture.tar.gz", "-C", "tar-gzip"],
        )
        .env("PATH", PATH),
    );
    for (flags, archive, extract, dir) in [
        ("-cf", "made.tar", "-xf", "tar-made"),
        ("-czf", "made.tar.gz", "-xzf", "tar-made-gzip"),
    ] {
        steps.push(
            Step::run(
                "{root}",
                &[bin, "tar", flags, archive, "-C", "tar-source", "."],
            )
            .env("PATH", PATH),
        );
        steps.push(
            Step::run("{root}", &["/usr/bin/tar", extract, archive, "-C", dir]).env("PATH", PATH),
        );
    }
    for dir in ["tar-plain", "tar-gzip", "tar-made", "tar-made-gzip"] {
        steps.push(
            Step::run(
                "{root}",
                &["/usr/bin/cmp", "tar-source/data", &format!("{dir}/data")],
            )
            .env("PATH", PATH),
        );
        steps.push(Step::Require {
            paths: vec![format!("{{root}}/{dir}/data")],
            exec: true,
        });
    }
    steps.extend(unpack_into("td-util-test-source", "{root}/zlib"));
    steps.extend(build_root_static_cc());
    // Compiled apart, so the link map loads the object from the build
    // directory rather than gcc's temporary.
    steps.push(
        Step::run(
            "{root}/zlib",
            &[
                "{root}/wb/cc",
                "-O2",
                &format!("-I{zlib}/include"),
                "-c",
                "-o",
                "{root}/minigzip.o",
                "test/minigzip.c",
            ],
        )
        .env("PATH", PATH),
    );
    steps.push(
        Step::run(
            "{root}/zlib",
            &[
                "{root}/wb/cc",
                "-o",
                "{root}/minigzip",
                "{root}/minigzip.o",
                &format!("{zlib}/lib/libz.a"),
            ],
        )
        .env("PATH", PATH)
        .env("TD_LINK_MAP", "{root}/minigzip.map"),
    );
    steps.push(build_root_link_map_check(
        "{root}/zlib",
        "{root}/minigzip.map",
        "minigzip",
        MINIGZIP_INPUTS,
        LinkedLibc::Archive,
    ));
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "mg='{{root}}/minigzip'; \
                     d='{{root}}/tools'; mkdir -p \"$d/t/s\" \"$d/x\" && cd \"$d\" || exit 1; \
                     printf 'a\\n' > t/a; printf 'b\\n' > t/s/b; \
                     '{bin}' cmp t/a t/a || {{ echo 'cmp of a file with itself must exit 0' >&2; exit 1; }}; \
                     '{bin}' cmp -s t/a t/s/b; \
                     [ $? -eq 1 ] || {{ echo 'cmp -s must exit 1 on differing files' >&2; exit 1; }}; \
                     '{bin}' diff -u t/a t/s/b > u.diff; \
                     [ $? -eq 1 ] || {{ echo 'diff must exit 1 on differing files' >&2; exit 1; }}; \
                     grep -q -x -F -- '+b' u.diff || {{ echo 'diff -u lost the added line' >&2; exit 1; }}; \
                     '{bin}' gzip -c t/a > a.gz && \"$mg\" -d < a.gz > a.out || {{ echo 'minigzip could not read td gzip' >&2; exit 1; }}; \
                     [ \"$(wc -c < a.gz)\" -ge 20 ] || {{ echo 'td gzip wrote no gzip member: minigzip -d would copy a headerless stream through' >&2; exit 1; }}; \
                     [ \"$(cat a.out; printf .)\" = \"$(printf 'a\\n.')\" ] || {{ echo 'td gzip round-tripped through minigzip to the wrong bytes' >&2; exit 1; }}; \
                     \"$mg\" < t/s/b > b.gz && '{bin}' zcat b.gz > b.out || {{ echo 'td zcat could not read zlib gzip' >&2; exit 1; }}; \
                     [ \"$(cat b.out; printf .)\" = \"$(printf 'b\\n.')\" ] || {{ echo 'td zcat decoded zlib gzip to the wrong bytes' >&2; exit 1; }}; \
                     gzip -d -c < a.gz > a.gnu || {{ echo 'GNU gzip could not read td gzip' >&2; exit 1; }}; \
                     [ \"$(cat a.gnu; printf .)\" = \"$(printf 'a\\n.')\" ] || {{ echo 'td gzip round-tripped through GNU gzip to the wrong bytes' >&2; exit 1; }}; \
                     gzip -c < t/s/b > b.gnu.gz && '{bin}' zcat b.gnu.gz > b.gnu || {{ echo 'td zcat could not read GNU gzip' >&2; exit 1; }}; \
                     [ \"$(cat b.gnu; printf .)\" = \"$(printf 'b\\n.')\" ] || {{ echo 'td zcat decoded GNU gzip to the wrong bytes' >&2; exit 1; }}; \
                     printf '07070100000000000041ED0000000000000000000000020000000100000000000000000000000000000000000000000000000200000000t\\00007070100000001000081A40000000000000000000000010000000100000006000000000000000000000000000000000000000400000000t/a\\000\\000\\000alpha\\n\\000\\00007070100000002000041ED0000000000000000000000020000000100000000000000000000000000000000000000000000000400000000t/s\\000\\000\\00007070100000003000081A40000000000000000000000010000000100000006000000000000000000000000000000000000000600000000t/s/b\\000bravo\\n\\000\\00007070100000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000B00000000TRAILER!!!\\000\\000\\000\\000' > g.cpio; \
                     [ \"$(wc -c < g.cpio)\" -eq 600 ] || {{ echo 'the GNU cpio fixture did not reproduce' >&2; exit 1; }}; \
                     [ \"$('{bin}' cpio -t -F g.cpio | tr '\\n' ' ')\" = 't t/a t/s t/s/b ' ] || {{ echo 'td cpio -t misread a GNU cpio newc archive' >&2; exit 1; }}; \
                     (cd x && '{bin}' cpio -i -d -F ../g.cpio) || {{ echo 'td cpio -i failed' >&2; exit 1; }}; \
                     [ \"$(cat x/t/a; printf .)\" = \"$(printf 'alpha\\n.')\" ] && [ \"$(cat x/t/s/b; printf .)\" = \"$(printf 'bravo\\n.')\" ] || {{ echo 'td cpio -i extracted the wrong bytes' >&2; exit 1; }}; \
                     '{bin}' sleep 0.01 || {{ echo 'sleep must take a fractional second' >&2; exit 1; }}"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    // The /proc-backed applets, gated on /proc being mounted in this sandbox.
    // `free` must report a non-zero MemTotal and `ps` must list PID 1 — asserting
    // real parsed content, not merely a zero exit — and `uname` the kernel's
    // name beside the compiled machine.
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "if [ -r /proc/meminfo ] && [ -r /proc/1/stat ]; then \
                         f=$('{bin}' free) || {{ echo 'td-util free failed' >&2; exit 1; }}; \
                         printf '%s\\n' \"$f\" | grep -q '^Mem:' || {{ echo 'free printed no Mem: row' >&2; exit 1; }}; \
                         t=$(printf '%s\\n' \"$f\" | grep '^Mem:' | tr -s ' ' | cut -d' ' -f2); \
                         [ \"$t\" -gt 0 ] 2>/dev/null || {{ echo \"free reported MemTotal '$t' — /proc/meminfo parse regressed\" >&2; exit 1; }}; \
                         '{bin}' free -h >/dev/null || {{ echo 'td-util free -h failed' >&2; exit 1; }}; \
                         p=$('{bin}' ps) || {{ echo 'td-util ps failed' >&2; exit 1; }}; \
                         printf '%s\\n' \"$p\" | grep -qE '^ +1 ' || {{ echo 'ps did not list PID 1 — /proc scan regressed' >&2; exit 1; }}; \
                         selected=$(ulimit -s 64 && exec '{bin}' ps -p 1 -o pid= -o stat= -o lstart=) || exit 1; \
                         printf '%s\\n' \"$selected\" | grep -qE '^1 [A-Z] [A-Z][a-z]{{2}} [A-Z][a-z]{{2}} +[0-9]{{1,2}} [0-9]{{2}}:[0-9]{{2}}:[0-9]{{2}} [0-9]{{4}}$' || exit 1; \
                     else \
                         echo 'note: /proc not mounted in this sandbox; free/ps content asserted by the boot oracle'; \
                     fi; \
                     if [ -r /proc/sys/kernel/ostype ]; then \
                         u=$('{bin}' uname -smo) || {{ echo 'td-util uname failed' >&2; exit 1; }}; \
                         [ \"$u\" = 'Linux x86_64 GNU/Linux' ] || {{ echo \"uname -smo printed '$u'\" >&2; exit 1; }}; \
                         r=$('{bin}' uname -r) && [ -n \"$r\" ] || {{ echo 'uname -r printed no release' >&2; exit 1; }}; \
                     else \
                         echo 'note: /proc not mounted in this sandbox; uname is asserted by the cmake build'; \
                     fi"
                ),
            ],
        )
        .env("PATH", PATH),
    );

    steps.push(Step::MkDir {
        path: "{out}".into(),
    });
    steps.push(Step::WriteFile {
        path: "{out}/result".into(),
        content: "PASS: td-util is a statically-linked ELF64 x86-64 executable (ET_EXEC) with no PT_INTERP and no dynamic NEEDED entry; it serves the checked applet roster, among them cat/chmod/chown/clear/cmp/cpio/diff/dmesg/flock/free/gen_init_cpio/gunzip/gzip/hwcheck/less/ln/mkdir/mv/od/printf/ps/readlink/reset/rm/sha256sum/sha512sum/sleep/tar/test/uname/which/zcat, dispatches through both the argv[0] and `td-util <applet>` forms, renames with mv and refuses its unimplemented forms, honours its exit codes (`which` 1 = not resolved, 2 = usage; `test` 0 = true, 1 = false, 2 = bad expression), digests with SHA-256 in a line coreutils sha256sum -c accepts, interoperates with zlib's minigzip, GNU gzip and a GNU cpio newc archive, and parses /proc for free/ps/uname where /proc is mounted\n".into(),
        exec: false,
    });
    steps.push(Step::Require {
        paths: vec!["{out}/result".into()],
        exec: false,
    });

    Recipe::mesboot("td-util-test", "1.0")
        .source_input("zlib-x86-64-source")
        .build_root()
        .native_inputs(&["td-util", "zlib-x86-64", "glibc-x86-64", "gcc-runtime"])
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check td-util-test: build-plan --auto builds td-util (td's static diagnostics, pager and initramfs userland multicall plus build tools: cat/chmod/chown/clear/cmp/cpio/diff/dmesg/flock/free/gunzip/gzip/hwcheck/less/ln/mkdir/mv/od/printf/ps/readlink/reset/rm/sha256sum/sleep/tar/test/uname/which/zcat and two more, statically linked by the pinned Rust toolchain through td-link against td glibc), asserts a self-contained static ELF64 x86-64 executable (ET_EXEC, no PT_INTERP, no dynamic NEEDED), and exercises the applet roster, both dispatch forms, the exit codes, and the /proc parsers"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-util-test 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::recipe;
    use crate::types::Step;

    /// td-util is never graded by its own tools: every step's PATH is the
    /// root's /usr/bin alone, and td-util is declared as the subject only.
    #[test]
    fn td_util_is_graded_only_by_the_roots_tools_and_zlib() {
        let recipe = recipe();
        crate::shared::assert_build_root_test(
            &recipe,
            &["td-util", "zlib-x86-64", "glibc-x86-64", "gcc-runtime"],
            &["td-util"],
        );
        assert_eq!(
            recipe.native_inputs.as_deref(),
            Some(
                ["td-util", "zlib-x86-64", "glibc-x86-64", "gcc-runtime"]
                    .map(str::to_string)
                    .as_slice()
            )
        );
        for step in recipe.steps.as_deref().unwrap_or_default() {
            if let Step::Run { argv, env, .. } = step {
                let paths: Vec<&str> = env
                    .iter()
                    .filter(|(key, _)| key == "PATH")
                    .map(|(_, value)| value.as_str())
                    .collect();
                assert_eq!(paths, [crate::shared::BUILD_ROOT_PATH], "{argv:?}");
            }
        }
        crate::shared::assert_probe_link_checked(
            &recipe,
            "minigzip",
            &["gcc-runtime", "zlib-x86-64"],
            crate::shared::LinkedLibc::Archive,
        );
    }
}
