//! The `stepcast` binary end to end, with `HOME` and `STEPCAST_HOME` in a
//! temporary folder: what each command prints to stdout and stderr, and its
//! exit code.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use stepcast::host::store::SessionStore;
use stepcast::protocol::FromExtension;

const FINISHED: &str = "2026-12-23T09-00-00-000-t1";
const RECORDING: &str = "2026-12-24T10-00-00-000-t2";

struct Env {
    _tmp: tempfile::TempDir,
    /// The temporary folder with symlinks resolved, as the binary sees its
    /// current folder (on macOS the temp folder is under a symlink).
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let env = Self { _tmp: tmp, root };
        fs::create_dir_all(env.home()).unwrap();
        fs::create_dir_all(env.stepcast_home()).unwrap();
        env
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn stepcast_home(&self) -> PathBuf {
        self.root.join("stepcast")
    }

    fn session(&self, name: &str) -> PathBuf {
        self.stepcast_home().join("sessions").join(name)
    }

    /// A finished session and one still being recorded (no `meta.json`).
    fn with_sessions(self) -> Self {
        let mut store = SessionStore::new(self.stepcast_home().join("sessions"));
        for name in [FINISHED, RECORDING] {
            store
                .handle(FromExtension::SessionStart {
                    limits: Vec::new(),
                    session: name.into(),
                    t: 1000.0,
                    url: "https://app.test".into(),
                    title: "App".into(),
                    request: None,
                    redact: true,
                })
                .unwrap();
        }
        store
            .handle(FromExtension::SessionEnd {
                session: FINISHED.into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap();
        // Dropping the store flushes the open session's events without ending it.
        drop(store);
        assert!(self.session(FINISHED).join("meta.json").is_file());
        assert!(!self.session(RECORDING).join("meta.json").exists());
        self
    }

    /// Stand-ins for `open` and `xdg-open` that write their argument to `opened`.
    fn fake_opener(&self) -> PathBuf {
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = self.root.join("opened");
        for name in ["open", "xdg-open"] {
            let script = bin.join(name);
            fs::write(
                &script,
                format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n", log.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    /// A host stand-in on `$STEPCAST_HOME/host.sock` that answers one request
    /// with `reply`. With `leaving`, it removes its socket before replying,
    /// as the host does when the browser closes while `stop` waits.
    fn fake_host(&self, reply: Value, leaving: bool) -> std::thread::JoinHandle<String> {
        let socket = self.stepcast_home().join("host.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            if leaving {
                fs::remove_file(&socket).unwrap();
            }
            conn.write_all(format!("{reply}\n").as_bytes()).unwrap();
            line
        })
    }

    fn report_path(&self, name: &str) -> String {
        self.session(name).join("report.html").display().to_string()
    }

    fn opened(&self) -> String {
        fs::read_to_string(self.root.join("opened")).unwrap_or_default()
    }

    /// The folder `stepcast install` looks in for browsers under this `HOME`.
    fn browsers_root(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home().join("Library/Application Support")
        } else {
            self.home().join(".config")
        }
    }

    fn chrome_dir(&self) -> PathBuf {
        let chrome = if cfg!(target_os = "macos") {
            "Google/Chrome"
        } else {
            "google-chrome"
        };
        self.browsers_root().join(chrome)
    }

    fn run(&self, args: &[&str]) -> Run {
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin")).chain(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            )),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_stepcast"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", self.home())
            .env("STEPCAST_HOME", self.stepcast_home())
            .env("PATH", path)
            .output()
            .unwrap();
        Run(output)
    }
}

struct Run(Output);

impl Run {
    fn stdout(&self) -> String {
        String::from_utf8(self.0.stdout.clone()).unwrap()
    }

    fn stderr(&self) -> String {
        String::from_utf8(self.0.stderr.clone()).unwrap()
    }

    fn code(&self) -> i32 {
        self.0.status.code().unwrap()
    }

    #[track_caller]
    fn success(&self) -> &Self {
        assert_eq!(
            self.code(),
            0,
            "stdout: {}\nstderr: {}",
            self.stdout(),
            self.stderr()
        );
        self
    }

    #[track_caller]
    fn failure(&self, code: i32) -> &Self {
        assert_eq!(
            self.code(),
            code,
            "stdout: {}\nstderr: {}",
            self.stdout(),
            self.stderr()
        );
        assert_eq!(self.stdout(), "", "nothing on stdout when a command fails");
        self
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn list_marks_sessions_that_have_not_ended() {
    let env = Env::new();
    let run = env.run(&["list"]);
    run.success();
    assert_eq!(run.stdout(), "");
    assert_eq!(run.stderr(), "No sessions yet.\n");

    let env = env.with_sessions();
    let run = env.run(&["list"]);
    run.success();
    assert_eq!(
        run.stdout(),
        format!(
            "{FINISHED}  (no report: run `stepcast report {FINISHED}`)\n\
             {RECORDING}  (recording or interrupted)\n"
        )
    );
    assert_eq!(run.stderr(), "");
}

#[test]
fn list_json_says_which_sessions_are_complete() {
    let env = Env::new();
    let run = env.run(&["list", "--json"]);
    run.success();
    assert_eq!(serde_json::from_str::<Value>(&run.stdout()).unwrap(), json!([]));

    let env = env.with_sessions();
    let run = env.run(&["list", "--json"]);
    run.success();
    assert_eq!(
        serde_json::from_str::<Value>(&run.stdout()).unwrap(),
        json!([
            { "name": FINISHED, "report": null, "complete": true },
            { "name": RECORDING, "report": null, "complete": false },
        ])
    );
}

#[test]
fn report_builds_finished_sessions_and_needs_force_for_the_rest() {
    let env = Env::new().with_sessions();

    let run = env.run(&["report", FINISHED]);
    run.success();
    let report = env.session(FINISHED).join("report.html");
    assert_eq!(run.stdout(), format!("{}\n", report.display()));
    assert!(report.is_file());

    let run = env.run(&["report", RECORDING]);
    run.failure(1);
    assert!(
        run.stderr().contains("may still be recording"),
        "{}",
        run.stderr()
    );
    assert!(
        run.stderr()
            .contains(&format!("stepcast report --force {RECORDING}")),
        "{}",
        run.stderr()
    );
    assert!(!env.session(RECORDING).join("report.html").exists());

    let run = env.run(&["report", "--force", RECORDING]);
    run.success();
    let report = env.session(RECORDING).join("report.html");
    assert_eq!(run.stdout(), format!("{}\n", report.display()));
    assert!(report.is_file());

    let run = env.run(&["list", "--json"]);
    let listed: Value = serde_json::from_str(&run.success().stdout()).unwrap();
    assert_eq!(
        listed[1]["complete"], false,
        "a forced report does not end the session"
    );
    let run = env.run(&["list"]);
    assert!(
        run.success()
            .stdout()
            .contains(&format!("{RECORDING}  (interrupted, report built)\n")),
        "{}",
        run.stdout()
    );

    for missing in ["missing", "../stepcast", ".hidden"] {
        let run = env.run(&["report", missing]);
        run.failure(1);
        assert!(run.stderr().contains("no session named"), "{}", run.stderr());
    }
    env.run(&["report"]).failure(2);
}

#[test]
fn report_no_video_prints_the_copy_and_leaves_the_report_there_too() {
    let env = Env::new().with_sessions();
    for (args, name) in [
        (&["report", "--no-video", FINISHED][..], FINISHED),
        (&["report", "--force", "--no-video", RECORDING][..], RECORDING),
    ] {
        let run = env.run(args);
        run.success();
        let copy = env.session(name).join("report-no-video.html");
        assert_eq!(run.stdout(), format!("{}\n", copy.display()));
        assert!(copy.is_file());
        // `open` and `list` look for this one.
        assert!(env.session(name).join("report.html").is_file());
        assert!(run.stderr().contains("had no report yet"), "{}", run.stderr());
        assert!(
            env.run(&["open", "--print", name])
                .success()
                .stdout()
                .ends_with("report.html\n")
        );
        // Built already, it is left as it is.
        fs::write(env.session(name).join("report.html"), "as it was").unwrap();
        env.run(args).success();
        let kept = fs::read_to_string(env.session(name).join("report.html")).unwrap();
        assert_eq!(kept, "as it was");
    }
}

#[test]
fn open_opens_reports_with_the_desktop_opener() {
    let env = Env::new().with_sessions();
    env.fake_opener();

    let run = env.run(&["open", FINISHED]);
    run.failure(1);
    assert!(
        run.stderr()
            .contains(&format!("build it with `stepcast report {FINISHED}`")),
        "{}",
        run.stderr()
    );

    let run = env.run(&["open", RECORDING]);
    run.failure(1);
    assert!(
        run.stderr().contains("may still be recording"),
        "{}",
        run.stderr()
    );
    assert!(run.stderr().contains("--force"), "{}", run.stderr());

    let run = env.run(&["open"]);
    run.failure(1);
    assert!(run.stderr().contains("no report yet"), "{}", run.stderr());
    assert_eq!(env.opened(), "", "nothing opened");

    env.run(&["report", FINISHED]).success();
    let report = env.session(FINISHED).join("report.html");
    let run = env.run(&["open", FINISHED]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", report.display()));
    assert_eq!(env.opened(), format!("{}\n", report.display()));

    // An older host wrote the report's own path into `latest`.
    fs::write(
        env.stepcast_home().join("latest"),
        format!("{}\n", report.display()),
    )
    .unwrap();
    let run = env.run(&["open"]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", report.display()));

    // `--print` only prints the path.
    let before = env.opened();
    let run = env.run(&["open", "--print"]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", report.display()));
    let run = env.run(&["open", "--print", FINISHED]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", report.display()));
    assert_eq!(env.opened(), before, "nothing more opened");
}

#[test]
fn open_follows_latest_to_a_session_folder() {
    let env = Env::new().with_sessions();
    env.fake_opener();
    let latest = env.stepcast_home().join("latest");

    // An empty `latest` names nothing.
    fs::write(&latest, "").unwrap();
    let run = env.run(&["open"]);
    run.failure(1);
    assert!(run.stderr().contains("no report yet"), "{}", run.stderr());

    // The host names the session folder; its report is not built yet (the
    // browser closed first).
    fs::write(&latest, env.session(FINISHED).display().to_string()).unwrap();
    for args in [&["open"][..], &["open", "--print"]] {
        let run = env.run(args);
        run.failure(1);
        assert!(
            run.stderr().contains(&format!(
                "no report yet; build it with `stepcast report {FINISHED}`"
            )),
            "{args:?}: {}",
            run.stderr()
        );
    }

    env.run(&["report", FINISHED]).success();
    let run = env.run(&["open"]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", env.report_path(FINISHED)));
    assert_eq!(env.opened(), format!("{}\n", env.report_path(FINISHED)));
    assert_eq!(
        fs::read_to_string(&latest).unwrap(),
        env.session(FINISHED).display().to_string(),
        "`latest` keeps naming the session folder"
    );

    // A session that has not ended needs --force.
    fs::write(&latest, format!("{}\n", env.session(RECORDING).display())).unwrap();
    let run = env.run(&["open"]);
    run.failure(1);
    assert!(
        run.stderr()
            .contains(&format!("stepcast report --force {RECORDING}")),
        "{}",
        run.stderr()
    );
}

#[test]
fn stop_prints_reports_newest_last() {
    let env = Env::new();
    let host = env.fake_host(
        json!({
            "type": "stopped",
            "reports": [env.report_path("a"), env.report_path("b")],
            "failed": [],
        }),
        false,
    );
    let run = env.run(&["stop"]);
    run.success();
    assert_eq!(
        run.stdout(),
        format!("{}\n{}\n", env.report_path("a"), env.report_path("b"))
    );
    assert_eq!(run.stderr(), "");
    assert_eq!(
        serde_json::from_str::<Value>(host.join().unwrap().trim()).unwrap(),
        json!({ "type": "stop" })
    );
}

#[test]
fn stop_names_sessions_without_a_report_on_stderr() {
    let env = Env::new();
    let _host = env.fake_host(
        json!({
            "type": "stopped",
            "reports": [env.report_path("a")],
            "failed": [{
                "session": "b",
                "dir": "/s/b",
                "reason": "session b was saved in /s/b, but its report could not be built: disk full; \
                           rebuild it with `stepcast report b`",
            }],
        }),
        false,
    );
    let run = env.run(&["stop"]);
    assert_eq!(run.code(), 1);
    assert_eq!(run.stdout(), format!("{}\n", env.report_path("a")));
    assert_eq!(
        run.stderr(),
        "stepcast: session b was saved in /s/b, but its report could not be built: disk full; \
         rebuild it with `stepcast report b`\n"
    );
}

#[test]
fn stop_treats_session_folders_as_sessions_without_a_report() {
    // The browser closed while `stop` waited: the host saved the sessions,
    // answered with their folders, and removed its socket on the way out.
    let env = Env::new().with_sessions();
    let _host = env.fake_host(
        json!({
            "type": "stopped",
            "reports": [env.report_path("a"), env.session(RECORDING), env.session(FINISHED)],
        }),
        true,
    );
    let run = env.run(&["stop"]);
    assert_eq!(run.code(), 1);
    assert_eq!(
        run.stdout(),
        format!("{}\n", env.report_path("a")),
        "no folder on stdout"
    );
    for name in [FINISHED, RECORDING] {
        assert!(
            run.stderr().contains(&format!(
                "session {name} was saved in {}, but the browser closed before its report \
                 was built; build it with `stepcast report {name}`",
                env.session(name).display()
            )),
            "{}",
            run.stderr()
        );
    }
    assert!(
        !run.stderr().contains("STEPCAST_HOME is set"),
        "the host replied: {}",
        run.stderr()
    );
}

#[test]
fn stop_fails_when_every_session_was_saved_without_a_report() {
    // The browser closed while `stop` waited, before any report was built:
    // the host lists each session with its folder, and leaves.
    let env = Env::new().with_sessions();
    let reason = |name: &str| {
        format!(
            "session {name} was saved in {}, but the host exited before building its report \
             (the browser closed the connection); build it with `stepcast report {name}`",
            env.session(name).display()
        )
    };
    let failed: Vec<Value> = [FINISHED, RECORDING]
        .iter()
        .map(|name| json!({ "session": name, "dir": env.session(name), "reason": reason(name) }))
        .collect();
    let _host = env.fake_host(
        json!({ "type": "stopped", "reports": [], "failed": failed }),
        true,
    );
    let run = env.run(&["stop"]);
    run.failure(1);
    assert_eq!(run.stdout(), "", "nothing was built, so no path");
    assert_eq!(
        run.stderr(),
        format!(
            "stepcast: {}\nstepcast: {}\n",
            reason(FINISHED),
            reason(RECORDING)
        )
    );
}

#[test]
fn a_report_that_cannot_be_built_names_its_folder() {
    let env = Env::new().with_sessions();
    // A folder where the report goes makes writing it fail.
    fs::create_dir_all(env.session(FINISHED).join("report.html").join("taken")).unwrap();
    let run = env.run(&["report", FINISHED]);
    run.failure(1);
    assert!(
        run.stderr().starts_with(&format!(
            "stepcast: building the report of {}: ",
            env.session(FINISHED).display()
        )),
        "{}",
        run.stderr()
    );
}

#[test]
fn a_host_reply_gets_no_stepcast_home_hint() {
    let env = Env::new();
    let _host = env.fake_host(
        json!({ "type": "error", "message": "the extension disconnected: the browser closed the connection" }),
        true,
    );
    let run = env.run(&["stop"]);
    run.failure(1);
    assert_eq!(
        run.stderr(),
        "stepcast: the extension disconnected: the browser closed the connection\n"
    );
}

#[test]
fn recording_commands_need_the_host() {
    let env = Env::new();
    for args in [&["start"][..], &["mark", "a note"], &["stop"]] {
        let run = env.run(args);
        run.failure(1);
        assert!(
            run.stderr().contains("stepcast: not running: open Chrome"),
            "{args:?}: {}",
            run.stderr()
        );
        assert!(
            run.stderr().contains("STEPCAST_HOME is set"),
            "{args:?}: {}",
            run.stderr()
        );
    }
    let run = env.run(&["start", "--match", ""]);
    run.failure(2);
}

#[test]
fn install_and_uninstall_write_and_remove_the_manifests() {
    let env = Env::new();

    let run = env.run(&["install"]);
    run.failure(1);
    assert!(run.stderr().contains("Open the browser once"), "{}", run.stderr());
    assert!(run.stderr().contains("--user-data-dir"), "{}", run.stderr());

    fs::create_dir_all(env.chrome_dir()).unwrap();
    let run = env.run(&["install"]);
    run.success();
    let manifest = env
        .chrome_dir()
        .join("NativeMessagingHosts/dev.stepcast.host.json");
    assert!(
        run.stdout()
            .contains(&format!("Registered with Google Chrome: {}", manifest.display())),
        "{}",
        run.stdout()
    );
    let exe = env!("CARGO_BIN_EXE_stepcast");
    assert!(
        run.stdout().contains(&format!("The browser will start {exe}")),
        "{}",
        run.stdout()
    );
    assert!(run.stderr().contains("Cargo build folder"), "{}", run.stderr());
    assert_eq!(read_json(&manifest)["path"], exe);
    assert_eq!(read_json(&manifest)["name"], "dev.stepcast.host");

    let run = env.run(&["uninstall"]);
    run.success();
    assert_eq!(
        run.stdout(),
        format!("Removed from Google Chrome: {}\n", manifest.display())
    );
    assert!(!manifest.exists());

    let run = env.run(&["uninstall"]);
    run.success();
    assert_eq!(run.stdout(), "stepcast was not registered with any browser.\n");
}

#[test]
fn install_into_a_user_data_dir() {
    let env = Env::new();
    let profile = env.root.join("playwright-profile");

    let run = env.run(&["install", "--user-data-dir", "playwright-profile"]);
    run.failure(1);
    assert!(run.stderr().contains("is not a folder"), "{}", run.stderr());
    assert!(!profile.exists());

    fs::create_dir_all(&profile).unwrap();
    // A relative DIR is taken from the current folder.
    let run = env.run(&["install", "--user-data-dir", "playwright-profile"]);
    run.success();
    assert!(
        run.stderr().contains("has no \"Local State\" file"),
        "{}",
        run.stderr()
    );
    fs::write(profile.join("Local State"), "{}").unwrap();
    let run = env.run(&["install", "--user-data-dir", "playwright-profile"]);
    run.success();
    // The binary under test is in a build folder: the command to run again
    // names the folder too.
    assert!(
        run.stderr().contains(&format!(
            "`stepcast install --user-data-dir \"{}\"`",
            profile.display()
        )),
        "{}",
        run.stderr()
    );
    assert!(!run.stderr().contains("Local State"), "{}", run.stderr());
    let manifest = profile.join("NativeMessagingHosts/dev.stepcast.host.json");
    assert!(
        run.stdout()
            .starts_with(&format!("Registered: {}\n", manifest.display())),
        "{}",
        run.stdout()
    );
    assert_eq!(read_json(&manifest)["path"], env!("CARGO_BIN_EXE_stepcast"));
    // Nothing is written to the browsers' usual folders.
    assert!(!env.browsers_root().exists());

    // A plain uninstall leaves it; uninstall with the folder removes it.
    env.run(&["uninstall"]).success();
    assert!(manifest.exists());
    let dir = profile.to_str().unwrap();
    let run = env.run(&["uninstall", "--user-data-dir", dir]);
    run.success();
    assert_eq!(run.stdout(), format!("Removed: {}\n", manifest.display()));
    assert!(!manifest.exists());
    let run = env.run(&["uninstall", "--user-data-dir", dir]);
    run.success();
    assert_eq!(run.stdout(), format!("stepcast was not registered in {dir}.\n"));

    // A folder that is gone is not an error either. It is named in full.
    let run = env.run(&["uninstall", "--user-data-dir", "deleted-profile"]);
    run.success();
    assert_eq!(
        run.stdout(),
        format!(
            "stepcast was not registered in {}.\n",
            env.root.join("deleted-profile").display()
        )
    );
}

#[test]
fn open_keeps_the_openers_output_off_stdout_and_does_not_wait_for_it() {
    let env = Env::new().with_sessions();
    let bin = env.fake_opener();
    env.run(&["report", FINISHED]).success();
    // Talks on stdout, then stays, as some `xdg-open`s do with their browser.
    // It keeps the stderr it was given, which is read here to its end.
    for name in ["open", "xdg-open"] {
        fs::write(
            bin.join(name),
            "#!/bin/sh\necho 'Opening in existing browser session.'\nexec sleep 60\n",
        )
        .unwrap();
    }
    let started = std::time::Instant::now();
    let run = env.run(&["open", FINISHED]);
    run.success();
    assert_eq!(run.stdout(), format!("{}\n", env.report_path(FINISHED)));
    // macOS's `open` always exits; an `xdg-open` still running has opened it.
    let limit = if cfg!(target_os = "macos") { 45 } else { 6 };
    assert!(started.elapsed().as_secs() < limit, "{:?}", started.elapsed());
}

#[test]
fn open_fails_when_the_opener_does() {
    let env = Env::new().with_sessions();
    let bin = env.fake_opener();
    env.run(&["report", FINISHED]).success();
    // Slow to fail, as an opener on a busy machine is: longer than a moment
    // on macOS, within it elsewhere, where one still running has succeeded.
    let delay = if cfg!(target_os = "macos") { "3" } else { "0.2" };
    for name in ["open", "xdg-open"] {
        fs::write(bin.join(name), format!("#!/bin/sh\nsleep {delay}\nexit 3\n")).unwrap();
    }
    let run = env.run(&["open", FINISHED]);
    run.failure(1);
    assert!(run.stderr().contains("could not open"), "{}", run.stderr());
}

#[test]
fn open_passes_on_what_the_opener_said() {
    let env = Env::new().with_sessions();
    let bin = env.fake_opener();
    env.run(&["report", FINISHED]).success();
    for name in ["open", "xdg-open"] {
        fs::write(
            bin.join(name),
            "#!/bin/sh\nprintf '\\n\\033[31mno handler for .html\\nmore\\n' >&2\nexit 3\n",
        )
        .unwrap();
    }
    let run = env.run(&["open", FINISHED]);
    run.failure(1);
    let stderr = run.stderr();
    // The whole colour sequence goes, not only its escape character.
    assert!(stderr.contains("): no handler for .html\n"), "{stderr:?}");
    assert!(!stderr.contains("more"), "{stderr:?}");
}

#[test]
fn a_browser_left_running_writes_its_errors_to_a_pipe_that_is_kept_read() {
    let env = Env::new().with_sessions();
    let bin = env.fake_opener();
    env.run(&["report", FINISHED]).success();
    let marker = env.root.join("marker");
    // Past `open`'s wait for the opener (8 s on macOS, 2 s elsewhere).
    let after = if cfg!(target_os = "macos") { 10 } else { 4 };
    for name in ["open", "xdg-open"] {
        // A browser run by the opener: still chatty once `open` has exited.
        // Its stderr is a pipe, not a file that grows while it runs; and
        // something still reads that pipe, or the write would end it with
        // SIGPIPE before it notes it is alive.
        fs::write(
            bin.join(name),
            format!(
                "#!/bin/sh
[ -p /dev/fd/2 ] && echo pipe >> '{m}'
sleep {after}
                 echo chatter >&2 && echo alive >> '{m}'
",
                m = marker.display()
            ),
        )
        .unwrap();
    }
    env.run(&["open", FINISHED]).success();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(after + 5);
    let mut noted = String::new();
    while std::time::Instant::now() < deadline {
        noted = fs::read_to_string(&marker).unwrap_or_default();
        if noted.contains("alive") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(noted, "pipe\nalive\n");
}

#[test]
fn open_without_a_terminal_keeps_the_browser_out_of_reach_of_ctrl_c() {
    let env = Env::new().with_sessions();
    let bin = env.fake_opener();
    env.run(&["report", FINISHED]).success();
    let groups = env.root.join("groups");
    for name in ["open", "xdg-open"] {
        // The opener's own id, then its process group's.
        fs::write(
            bin.join(name),
            format!(
                "#!/bin/sh\necho $$ $(ps -o pgid= -p $$) > '{}'\n",
                groups.display()
            ),
        )
        .unwrap();
    }
    env.run(&["open", FINISHED]).success();
    let written = fs::read_to_string(groups).unwrap();
    let ids: Vec<&str> = written.split_whitespace().collect();
    assert_eq!(ids[0], ids[1], "it leads its own process group: {written}");
}

#[test]
fn install_works_from_a_deleted_folder() {
    let env = Env::new();
    fs::create_dir_all(env.chrome_dir()).unwrap();
    let gone = env.root.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", r#"rmdir "$PWD" && exec "$0" install"#])
        .arg(env!("CARGO_BIN_EXE_stepcast"))
        .current_dir(&gone)
        .env_clear()
        .env("HOME", env.home())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let run = Run(output);
    run.success();
    assert!(!gone.exists());
    assert!(
        run.stdout().contains(&format!(
            "The browser will start {}\n",
            env!("CARGO_BIN_EXE_stepcast")
        )),
        "{}",
        run.stdout()
    );
}
