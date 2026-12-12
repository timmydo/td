#![allow(clippy::unwrap_used)]
use std::io::Write;
use std::process::{Command, Stdio};
use td_alloc::Budget;
use td_awk::{Error, Machine, Output, Program};

fn run(args: &[&str], input: &[u8], expected: i32) -> Vec<u8> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-awk"))
        .args(args)
        .env("ROOT", "/a b")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(expected), "{:?}", output);
    if expected == 0 {
        assert!(output.stderr.is_empty())
    }
    output.stdout
}

#[test]
fn fields_patterns_and_exit() {
    assert_eq!(
        run(
            &[
                "-F",
                r"\t",
                "-v",
                "key=cli",
                r#"$1=="asset" && $2==key {print $3; exit} END {print NR}"#
            ],
            b"asset\tother\t1\nasset\tcli\tsecond\nasset\tcli\tthird\n",
            0
        ),
        b"second\n2\n"
    );
    let check = r#"$2 == file && length($1)==8 && $1 !~ /[^A-Fa-f0-9]/ {
        print tolower($1)
        seen=1
        exit
    }
    END {if (!seen) exit 1}"#;
    for (data, status, expected) in [
        ("ABCdef45    archive", 0, "abcdef45\n"),
        ("ABCdef4X archive", 1, ""),
        ("ffff archive", 1, ""),
    ] {
        assert_eq!(
            run(&["-vfile=archive", check], data.as_bytes(), status),
            expected.as_bytes()
        );
    }
}

#[test]
fn folded_byte_stream_and_function_scope() {
    let program = r#"
    function emit(value, local) {
        local=++count
        if (local > 1 &&
            (value != "" || !count)) {
            print local "\t" value
        }
    }
    BEGIN {local=42}
    {
        for(i=1; i<=length($0); i++){
            ch=substr($0,i,1)
            if(ch=="\""){
                if(inside) {emit(word); word=""}
                inside=!inside
                continue
            }
            if(inside) word=word ch
        }
    }
    END {if(inside) exit 1; print local}
    "#;
    assert_eq!(
        run(&[program], b"{\"name\":\"d\xc3\n\xa9mo\"}\n", 0),
        b"2\td\xc3\xa9mo\n42\n"
    );
    assert_eq!(run(&[program], b"\"bad", 1), b"");
}

#[test]
fn mount_paths_and_substitution() {
    let program = r#"BEGIN {root=ENVIRON["ROOT"]}
    {p=$5; gsub(/\\040/, " ", p); gsub(/\\134/, "\\", p)
     if(p==root || index(p,root "/")==1) blocked=1}
    END {exit blocked ? 1 : 0}"#;
    run(&[program], b"1 2 3 4 /a\\040b/subdir\n", 1);
    run(&[program], b"1 2 3 4 /a\\040bb\n", 0);
    assert_eq!(
        run(
            &[r#"{gsub(/[[:digit:]]+/,"<&>"); print $0, NF}"#],
            b"ab123 2\n",
            0
        ),
        b"ab<123> <2> 2\n"
    );
}

#[test]
fn counters_and_field_updates() {
    assert_eq!(
        run(
            &[
                "-F:",
                r#"BEGIN {OFS=":"} /^#/ {next} {sum[$1]+=$2; $2=sum[$1]; print} END {print FNR,NF}"#
            ],
            b"#header\na:12\nb:4\na:23",
            0
        ),
        b"a:12\nb:4\na:35\n4:2\n"
    );
    assert_eq!(
        run(
            &[
                r#"function twice(x){return x*2} BEGIN {i=0; while (i<5) {if(i==3)break; print twice(i++)}}"#
            ],
            b"",
            0
        ),
        b"0\n2\n4\n"
    );
    assert!(run(&["{print $NF}", "Cargo.toml"], b"", 0).starts_with(b"[package]"));
}
#[test]
fn errors_are_nonzero() {
    for s in [
        "{print (1}",
        "BEGIN {x=1/0}",
        "{print $1 > path}",
        "function f(){f()} BEGIN {f()}",
        "BEGIN {x=1; x[1]=1}",
        "BEGIN {x[1]=1; print x}",
        "BEGIN {unknown()}",
        "BEGIN {NF=-1}",
        "BEGIN {FILENAME[1]=1}",
        "/[/",
    ] {
        run(&[s], b"", 2);
    }
    let status = Command::new(env!("CARGO_BIN_EXE_td-awk"))
        .arg("BEGIN {print 1}")
        .stdout(
            std::fs::File::options()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!status.status.success());
    assert!(!status.stderr.is_empty());
}

struct Sink;
impl Output for Sink {
    fn write(&mut self, _: &[u8]) -> td_awk::Result<()> {
        Ok(())
    }
}
#[test]
fn allocation_refusals() {
    fn probe(b: &Budget) -> td_awk::Result<()> {
        let program = Program::parse(b, r#"{print tolower($1) $2}"#)?;
        let mut sink = Sink;
        let mut m = Machine::new(&program, b, &mut sink)?;
        m.begin()?;
        m.record(b"Hello world")?;
        m.end()?;
        Ok(())
    }
    for i in 0..200 {
        match probe(&Budget::with_reservation_limit(65536, i).unwrap()) {
            Ok(()) => {
                assert!(i > 0);
                return;
            }
            e => assert_eq!(e, Err(Error::Memory)),
        }
    }
    assert!(probe(&Budget::new(65536).unwrap()).is_ok());
    assert!(probe(&Budget::with_reservation_limit(65536, 200).unwrap()).is_ok());
}

#[test]
fn files_and_record_boundaries() {
    assert_eq!(
        run(&["-f", "tests/records.awk", "Cargo.toml"], b"", 0),
        b"Cargo.toml 1 [package]\n1\n"
    );
    let mut data = vec![b'A'; 65537];
    data.extend_from_slice(b"\n\nend");
    assert_eq!(
        run(&["{ print NR,length,substr($0,2,1) }"], &data, 0),
        b"1 65537 A\n2 0 \n3 3 n\n"
    );
    assert_eq!(
        run(
            &["-F[,:]+", r#"{print NF,$2,$NF}"#],
            b"one,,,two:three\n",
            0
        ),
        b"3 two three\n"
    );
    assert_eq!(
        run(
            &["BEGIN {print (0 && 1/0), (1 || 1/0); exit 3} END {print 5}"],
            b"",
            3
        ),
        b"0 1\n5\n"
    );
}

#[test]
fn regex_literals_and_division_assignment() {
    assert_eq!(run(&[r"/\t/"], b"\t\nt\n", 0), b"\t\n");
    assert_eq!(run(&[r"/=/ {x=8; x/=2; print x}"], b"a=b\n", 0), b"4\n");
    assert_eq!(run(&[r"/\056/ && /\./"], b".\nx\n", 0), b".\n");
}

#[test]
fn field_count_rebuilds_the_record() {
    assert_eq!(run(&["END {print NR,FNR,NF}"], b"", 0), b"0 0 0\n");
    assert_eq!(
        run(
            &[r#"BEGIN {OFS=":"} {NF--; print; print $3; NF=4; print}"#],
            b"one two three\n",
            0
        ),
        b"one:two\n\none:two::\n"
    );
}

#[test]
fn print_evaluates_all_arguments_before_writing() {
    let s = r#"function f() {print "inner"; return "end"}
        BEGIN {print("outer",f()); x="v"; print x (1+2), (2>1); print (2+2)*2; print int(1e20)==1e20}"#;
    assert_eq!(run(&[s], b"", 0), b"inner\nouter end\nv3 1\n8\n1\n");
}

#[test]
fn regex_stack_and_lexical_escapes() {
    let deep = format!("/{}x{}/", "(".repeat(5001), ")".repeat(5001));
    run(&[&deep], b"", 2);
    assert_eq!(run(&[r#"BEGIN {print ("\\" ~ /^[\"]$/)}"#], b"", 0), b"0\n");
    assert_eq!(
        run(
            &["function f(x){return x+1} BEGIN {print f\\\n(2)}"],
            b"",
            0
        ),
        b"3\n"
    );
}

#[test]
fn fields_preserve_carriage_returns_and_assigned_string_type() {
    assert_eq!(run(&["{print NF,length($1)}"], b"a\rb\n", 0), b"1 3\n");
    assert_eq!(
        run(
            &[r#"BEGIN {$0="001"; print ($0==1); $0=1; print ($0==1)}"#],
            b"",
            0
        ),
        b"0\n1\n"
    );
}

#[test]
fn nested_print_comparisons_and_concatenation() {
    let source = r#"BEGIN {print int(2 > 1); a[1]="hit"; print a[2 > 1]
        for(i=0;i<3;i++); print i
        print "flag=" !0, "value=" .5}"#;
    assert_eq!(run(&[source], b"", 0), b"1\nhit\n3\nflag=1 value=0.5\n");
}

#[test]
fn stdin_program_and_command_line_escapes() {
    assert_eq!(run(&["-f", "-"], b"BEGIN {print 7}\n", 0), b"7\n");
    assert_eq!(
        run(
            &["-v", "v=end\\", "-F", "\\", "{print v,$2}"],
            b"1\\two\n",
            0
        ),
        b"end\\ two\n"
    );
}

#[test]
fn rejects_invalid_targets_before_running_begin() {
    for bad in [
        "1=2",
        "(x+y)++",
        "++3",
        "length()+=1",
        "(x)=1",
        "++if",
        "++int",
        "substr=1",
        "sin=1",
        "int[0]=1",
    ] {
        assert!(run(&[&format!("BEGIN {{print 1}} {{{bad}}}")], b"", 2).is_empty());
    }
}

#[test]
fn empty_record_assignment_and_prefix_concatenation() {
    assert_eq!(
        run(
            &[r#"BEGIN {$0=x; print (x==0), ($0==0); print "i=" ++i, "j=" --j}"#],
            b"",
            0
        ),
        b"1 1\ni=1 j=-1\n"
    );
}

#[test]
fn grouped_record_reads_fit_a_two_copy_budget() {
    let b = Budget::new(80 * 1024).unwrap();
    let p = Program::parse(&b, "{print length(($0)), substr((($0)),1,1)}").unwrap();
    let mut sink = Sink;
    let mut m = Machine::new(&p, &b, &mut sink).unwrap();
    m.begin().unwrap();
    m.record(&[b'x'; 32 * 1024]).unwrap();
}
