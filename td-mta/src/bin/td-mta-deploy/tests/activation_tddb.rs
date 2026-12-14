#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use crate::tests::UNLIMITED;
use std::os::unix::fs::symlink;
use std::time::{Duration, SystemTime};

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_procfs_status_of_no_size_is_read_to_its_end() {
    // procfs reports st_size 0 for a status that holds kilobytes.
    let status = Path::new("/proc/self/status");
    assert_eq!(fs::metadata(status).unwrap().len(), 0);
    let (resident, peak) = process_memory(&UNLIMITED, status).unwrap();
    assert!(resident > 0 && peak >= resident, "{resident} {peak}");
}

#[test]
fn the_server_is_up_once_its_admin_socket_is_0600() {
    let dir = td_fs::TempDir::new("tddb-socket").unwrap();
    let socket = dir.path().join("socket");
    assert!(!socket_ready(&socket).unwrap());
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // Bound under the unit's UMask=0077, before the server's chmod.
    mode(&socket, 0o700);
    assert!(!socket_ready(&socket).unwrap());
    mode(&socket, 0o600);
    assert!(socket_ready(&socket).unwrap());
    let file = dir.path().join("file");
    fs::write(&file, b"").unwrap();
    mode(&file, 0o600);
    assert!(!socket_ready(&file).unwrap());
}

#[test]
fn a_kept_tools_node_is_its_owners_alone_and_no_link() {
    let dir = td_fs::TempDir::new("tddb-trust").unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let file = dir.path().join("deployment-inputs.json");
    fs::write(&file, b"{}").unwrap();
    mode(&file, 0o644);
    let meta = |p: &Path| fs::symlink_metadata(p).unwrap();
    assert!(trusted_node(&meta(&file), uid, false));
    assert!(!trusted_node(&meta(&file), uid, true));
    assert!(!trusted_node(&meta(&file), uid.wrapping_add(1), false));
    mode(&file, 0o664);
    assert!(!trusted_node(&meta(&file), uid, false));
    mode(&file, 0o644);
    let link = dir.path().join("link");
    symlink(&file, &link).unwrap();
    assert!(!trusted_node(&meta(&link), uid, false));
    mode(dir.path(), 0o755);
    assert!(trusted_node(&meta(dir.path()), uid, true));
    mode(dir.path(), 0o775);
    assert!(!trusted_node(&meta(dir.path()), uid, true));
    mode(dir.path(), 0o700);
}

#[test]
fn installing_tools_keeps_the_new_release_and_the_one_before() {
    let dir = td_fs::TempDir::new("tddb-prune").unwrap();
    let base = SystemTime::now() - Duration::from_secs(3600);
    for (i, name) in ["git-aaaa", "git-cccc", "git-bbbb", "git-new"]
        .iter()
        .enumerate()
    {
        let release = dir.path().join(name);
        fs::create_dir(&release).unwrap();
        let stamp = File::create(release.join("deployment-inputs.json")).unwrap();
        stamp
            .set_modified(base + Duration::from_secs(60 * i as u64))
            .unwrap();
    }
    fs::create_dir_all(dir.path().join("stage-41-0/d")).unwrap();
    fs::write(dir.path().join("notes"), b"not a release").unwrap();
    let mut removed = prune_tools(&UNLIMITED, dir.path(), "git-new").unwrap();
    removed.sort();
    assert_eq!(removed, ["git-aaaa", "git-cccc", "stage-41-0"]);
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["git-bbbb", "git-new", "notes"]);
    // Alone, the new release keeps itself.
    assert!(prune_tools(&UNLIMITED, dir.path(), "git-new")
        .unwrap()
        .is_empty());
}

#[test]
fn a_stale_td_db_scratch_is_removed_and_never_rollback_material() {
    let root = td_fs::TempDir::new("tddb-scratch").unwrap();
    let (volume, jobs) = (root.path().join("volume"), root.path().join("jobs"));
    let scratch = volume.join(format!("{SCRATCH}0123456789abcdef01234567"));
    let copy = volume.join("deploy-0123456789abcdef01234567");
    let old_job = jobs.join("deploy-abcd1234");
    let own_job = jobs.join("deploy-ffff0000");
    for dir in [&scratch, &copy, &old_job, &own_job] {
        fs::create_dir_all(dir.join("d")).unwrap();
    }
    fs::create_dir_all(old_job.join(JOB_SCRATCH).join("run")).unwrap();
    fs::create_dir_all(own_job.join(JOB_SCRATCH)).unwrap();
    fs::write(old_job.join("receipt.json"), b"{}").unwrap();
    let name = scratch.file_name().unwrap().to_str().unwrap();
    assert!(crate::physical::scratch_name(name));
    assert!(!super::super::retire::material_name(name));
    assert!(super::super::retire::material_name(
        "deploy-0123456789abcdef01234567"
    ));
    let mut removed = crate::physical::remove_scratch(&UNLIMITED, &volume, &jobs, |n| {
        n != "deploy-ffff0000" && numbered_name(n, "deploy-")
    })
    .unwrap();
    removed.sort();
    assert_eq!(removed, [old_job.join(JOB_SCRATCH), scratch.clone()]);
    // A recovery copy, the job's receipt and this job's own scratch stay.
    assert!(copy.is_dir() && old_job.join("receipt.json").is_file());
    assert!(own_job.join(JOB_SCRATCH).is_dir() && !scratch.exists());
    // Asked to, it takes a job's own scratch too; then none is left.
    assert_eq!(
        crate::physical::remove_scratch(&UNLIMITED, &volume, &jobs, |_| true).unwrap(),
        [own_job.join(JOB_SCRATCH)]
    );
    assert!(
        crate::physical::remove_scratch(&UNLIMITED, &volume, &jobs, |_| true)
            .unwrap()
            .is_empty()
    );
    assert!(crate::physical::remove_scratch(
        &UNLIMITED,
        &root.path().join("none"),
        &root.path().join("none"),
        |_| true
    )
    .unwrap()
    .is_empty());
}

#[test]
fn a_tools_log_is_text_and_its_last_line_names_the_failure() {
    assert_eq!(last_line("a\nb: refused\n\n  \n"), "b: refused");
    assert_eq!(last_line(""), "no output");
}

/// Set in the child this test runs under `umask 077`, the controller's.
const UMASK_CHILD: &str = "TD_MTA_TEST_TDDB_UMASK_CHILD";

#[test]
fn the_tools_directory_made_under_the_controllers_umask_is_shared() {
    let uid = fs::metadata("/proc/self").unwrap().uid();
    if let Some(base) = std::env::var_os(UMASK_CHILD) {
        let base = Path::new(&base);
        // The mode mkdir alone gives, and the helper's.
        fs::DirBuilder::new()
            .mode(0o755)
            .create(base.join("plain"))
            .unwrap();
        shared_dir(&base.join("td-db"), uid).unwrap();
        return;
    }
    let dir = td_fs::TempDir::new("tddb-umask").unwrap();
    let name = concat!(module_path!(), "::")
        .split_once("::")
        .unwrap()
        .1
        .to_string()
        + "the_tools_directory_made_under_the_controllers_umask_is_shared";
    let status = std::process::Command::new("sh")
        .args([
            "-c",
            "umask 077 && exec \"$0\" --exact \"$1\" --test-threads=1",
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(&name)
        .env(UMASK_CHILD, dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    let meta = |p: &str| fs::symlink_metadata(dir.path().join(p)).unwrap();
    // The child ran, under the umask.
    assert_eq!(meta("plain").mode() & 0o7777, 0o700);
    assert_eq!(meta("td-db").mode() & 0o7777, 0o755);
    assert!(shared_node(&meta("td-db"), uid, true, false));
}

#[test]
fn an_existing_tools_directory_is_mended_or_refused() {
    let dir = td_fs::TempDir::new("tddb-shared").unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let tools = dir.path().join("td-db");
    let meta = |p: &Path| fs::symlink_metadata(p).unwrap();
    fs::create_dir(&tools).unwrap();
    // As an earlier job's mkdir under UMask=0077 left it.
    mode(&tools, 0o700);
    assert!(trusted_node(&meta(&tools), uid, true));
    assert!(!shared_node(&meta(&tools), uid, true, false));
    shared_dir(&tools, uid).unwrap();
    assert_eq!(meta(&tools).mode() & 0o7777, 0o755);
    mode(&tools, 0o775);
    assert!(shared_dir(&tools, uid).is_err());
    assert_eq!(meta(&tools).mode() & 0o7777, 0o775);
    mode(&tools, 0o755);
    assert!(shared_dir(&tools, uid.wrapping_add(1)).is_err());
    let link = dir.path().join("link");
    symlink(&tools, &link).unwrap();
    assert!(shared_dir(&link, uid).is_err());
}

#[test]
fn a_kept_tools_file_is_readable_and_an_executable_runnable_by_others() {
    let dir = td_fs::TempDir::new("tddb-shared-file").unwrap();
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let file = dir.path().join("td-db-server");
    fs::write(&file, b"").unwrap();
    let meta = |p: &Path| fs::symlink_metadata(p).unwrap();
    mode(&file, 0o600);
    assert!(trusted_node(&meta(&file), uid, false));
    assert!(!shared_node(&meta(&file), uid, false, false));
    mode(&file, 0o644);
    assert!(shared_node(&meta(&file), uid, false, false));
    assert!(!shared_node(&meta(&file), uid, false, true));
    mode(&file, 0o755);
    assert!(shared_node(&meta(&file), uid, false, true));
}

#[test]
fn only_a_missing_installer_source_predates_the_tools() {
    assert!(installer_present(Some(0)).is_ok());
    let predates = installer_present(Some(1)).unwrap_err().to_string();
    assert!(predates.contains("predates the td-db tools"), "{predates}");
    for code in [Some(2), Some(125), Some(126), None] {
        let error = installer_present(code).unwrap_err().to_string();
        assert!(!error.contains("predates"), "{code:?} {error}");
    }
}

#[test]
fn the_scratch_copy_is_td_db_scratch_and_never_rollback_material() {
    let root = td_fs::TempDir::new("tddb-copy").unwrap();
    let (volume, run) = (root.path().join("v"), root.path().join("r"));
    fs::create_dir(&volume).unwrap();
    fs::create_dir(&run).unwrap();
    let (work, runtime) = crate::physical::scratch_directories(&UNLIMITED, &volume, &run).unwrap();
    let name = work.file_name().unwrap().to_str().unwrap();
    assert!(crate::physical::scratch_name(name), "{name}");
    assert!(!super::super::retire::material_name(name), "{name}");
    assert!(runtime.starts_with(&run));
    let runtime_name = runtime.file_name().unwrap().to_str().unwrap();
    assert!(runtime_name.starts_with(RUN_SCRATCH), "{runtime_name}");
    let removed = crate::physical::remove_scratch(&UNLIMITED, &volume, &run, |_| false).unwrap();
    assert_eq!(removed, [work]);
    let removed = crate::physical::remove_run_scratch(&UNLIMITED, &run).unwrap();
    assert_eq!(removed, [runtime]);
}

#[test]
fn a_killed_td_db_jobs_runtime_directory_is_removed_and_no_recovery_copys() {
    let root = td_fs::TempDir::new("tddb-run").unwrap();
    let run = root.path();
    let stale = run.join(format!("{RUN_SCRATCH}0123456789abcdef01234567"));
    let recovery = run.join("td-mta-recovery-0123456789abcdef01234567");
    let short = run.join(format!("{RUN_SCRATCH}0123"));
    for dir in [&stale, &recovery, &short] {
        fs::create_dir_all(dir.join("local")).unwrap();
    }
    fs::write(stale.join("rehearsal-password"), b"00").unwrap();
    assert_eq!(
        crate::physical::remove_run_scratch(&UNLIMITED, run).unwrap(),
        std::slice::from_ref(&stale)
    );
    assert!(!stale.exists() && recovery.is_dir() && short.is_dir());
    assert!(crate::physical::remove_run_scratch(&UNLIMITED, run)
        .unwrap()
        .is_empty());
    let file = run.join(format!("{RUN_SCRATCH}89abcdef0123456789abcdef"));
    fs::write(&file, b"").unwrap();
    assert!(crate::physical::remove_run_scratch(&UNLIMITED, run).is_err());
}

#[test]
fn a_killed_jobs_td_db_units_are_found_to_stop_and_no_others() {
    let cut = "td_cut_0123456789abcdef0123456789abcdef";
    let listing = format!(
        "td-mta-tddb-ffff0000-serve.service loaded deactivating stop-sigterm serve\n\
         td-mta-trial-{cut}-scratch.service loaded active running postgres\n\
         td-mta-trial-{cut}-migration.service loaded active running postgres\n\
         td-mta-trial-td_cut_0123-scratch.service loaded active running postgres\n\
         td-mta-holder-{cut}-scratch.service loaded active running holder\n\
         td-mta-tddb-bad-serve.service loaded active running other\n\
         td-mta-tddb-ffff0000-.service loaded active running other\n\
         td-mta-imap.service loaded active running imap\n\
         td-mta-tddb-ffff0000-serve.timer loaded active waiting timer\n\
         \n"
    );
    assert_eq!(
        tddb_units(&UNLIMITED, &listing).unwrap(),
        [
            "td-mta-tddb-ffff0000-serve.service".to_string(),
            format!("td-mta-trial-{cut}-scratch.service")
        ]
    );
    assert!(tddb_units(&UNLIMITED, "").unwrap().is_empty());
}

#[test]
fn a_unit_is_waited_on_only_while_it_starts_or_runs() {
    for state in ["active", "activating"] {
        assert!(running(state), "{state}");
    }
    for state in ["failed", "inactive", "deactivating", ""] {
        assert!(!running(state), "{state}");
    }
}

#[test]
fn a_dangling_link_where_a_release_goes_is_no_cause_to_build() {
    let dir = td_fs::TempDir::new("tddb-absent").unwrap();
    let release = dir.path().join("git-0123");
    assert!(absent(&release).unwrap());
    symlink(dir.path().join("gone"), &release).unwrap();
    assert!(!absent(&release).unwrap());
    fs::remove_file(&release).unwrap();
    fs::create_dir(&release).unwrap();
    assert!(!absent(&release).unwrap());
}

#[test]
fn a_job_entry_that_is_no_directory_is_passed_over() {
    let root = td_fs::TempDir::new("tddb-entries").unwrap();
    let (volume, jobs) = (root.path().join("volume"), root.path().join("jobs"));
    fs::create_dir_all(&volume).unwrap();
    fs::create_dir_all(&jobs).unwrap();
    // A stray file, and a link to a directory holding scratch.
    fs::write(jobs.join("deploy-abcd0000"), b"").unwrap();
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir_all(elsewhere.join(JOB_SCRATCH)).unwrap();
    symlink(&elsewhere, jobs.join("deploy-abcd0001")).unwrap();
    let removed = crate::physical::remove_scratch(&UNLIMITED, &volume, &jobs, |n| {
        numbered_name(n, "deploy-")
    })
    .unwrap();
    assert!(removed.is_empty(), "{removed:?}");
    assert!(elsewhere.join(JOB_SCRATCH).is_dir());
}
