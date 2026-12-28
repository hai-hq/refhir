//! Command-line flags, through the real binary: the ones that print something and exit, and the
//! rules about which flags may be combined.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{exits, free_port, serves, start, Scratch, UNUSABLE_POSTGRES};

fn refhir(flag: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_refhir"))
        .arg(flag)
        // Never pick up a config file or database from the machine running the tests.
        .env_remove("REFHIR_CONFIG")
        .env_remove("REFHIR_POSTGRES_URL")
        .current_dir(std::env::temp_dir())
        .output()
        .expect("run refhir")
}

#[test]
fn version_flags_print_the_crate_version_and_exit() {
    let expected = format!("refhir {}", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = refhir(flag);
        assert!(out.status.success(), "{flag} failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
    }
}

#[test]
fn help_mentions_the_version_flag() {
    let out = refhir("--help");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--version"));
}

const ONE_DATABASE: &str = "pass only one of --sqlite, --memory, or --postgres";

fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut all = Vec::new();
    for at in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(at);
        for mut tail in permutations(&rest) {
            tail.insert(0, head.clone());
            all.push(tail);
        }
    }
    all
}

/// The flags used to be applied in a fixed order (`--sqlite`, then `--memory`, then `--postgres`),
/// each clearing the others, so one of them won whatever order the command line gave: `--memory`
/// beat `--sqlite`, and `--postgres` beat both. A SQLite file that was asked for was left alone.
#[test]
fn naming_more_than_one_database_is_refused_in_every_order() {
    let dir = Scratch::new("cli-conflict");
    let file = dir.join("named.sqlite");
    let file_arg = file.to_str().unwrap();
    let flags: [Vec<&str>; 3] = [
        vec!["--sqlite", file_arg],
        vec!["--memory"],
        vec!["--postgres", UNUSABLE_POSTGRES],
    ];

    // Every ordered pair, and every ordering of all three.
    let mut orders = permutations(&[0, 1, 2]);
    for first in 0..3 {
        for second in 0..3 {
            if first != second {
                orders.push(vec![first, second]);
            }
        }
    }
    assert_eq!(orders.len(), 12);
    let mut lines: Vec<Vec<&str>> = orders
        .iter()
        .map(|order| order.iter().flat_map(|at| flags[*at].clone()).collect())
        .collect();
    // The same one twice, and other flags in between.
    lines.push(vec!["--sqlite", file_arg, "--sqlite", file_arg]);
    lines.push(vec![
        "--postgres",
        UNUSABLE_POSTGRES,
        "--postgres",
        UNUSABLE_POSTGRES,
    ]);
    lines.push(vec![
        "--memory",
        "--bind",
        "127.0.0.1:0",
        "--sqlite",
        file_arg,
    ]);
    for mut args in lines {
        args.extend(["--bind", "127.0.0.1:0"]);
        let output = exits(&dir, &args);
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {said}");
        assert_eq!(said, format!("refhir: {ONE_DATABASE}\n"), "{args:?}");
        assert!(!file.exists(), "{args:?} opened the SQLite file");
    }

    // It is the command line that is refused, before the settings are read.
    let broken = dir.join("broken.toml");
    std::fs::write(&broken, "[database\nkind = = =\n").unwrap();
    let output = exits(
        &dir,
        &[
            "--config",
            broken.to_str().unwrap(),
            "--memory",
            "--sqlite",
            file_arg,
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("refhir: {ONE_DATABASE}\n")
    );
}

/// A database flag followed by another flag has no value, and was read as the value instead: it
/// opened a SQLite file named `--memory`.
#[test]
fn a_database_flag_does_not_take_the_next_flag_as_its_value() {
    let dir = Scratch::new("cli-novalue");
    for (args, said) in [
        (
            ["--sqlite", "--memory"],
            "refhir: --sqlite needs a value, not the flag --memory\n",
        ),
        (
            ["--postgres", "--sqlite"],
            "refhir: --postgres needs a value, not the flag --sqlite\n",
        ),
    ] {
        let output = exits(&dir, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), said, "{args:?}");
    }
    assert!(!dir.join("--memory").exists(), "a file named after a flag");
}

/// "CLI flags override the file", and the environment: one flag on the command line replaces
/// whatever database the settings name, and is not a conflict with it.
#[test]
fn one_database_flag_still_overrides_the_settings() {
    let dir = Scratch::new("cli-override");
    let from_file = dir.join("from-file.sqlite");
    let from_flag = dir.join("from-flag.sqlite");
    let from_env = dir.join("from-env.sqlite");
    let write_config = |body: String| {
        let path = dir.join("settings.toml");
        std::fs::write(&path, format!("[database]\n{body}")).unwrap();
        path
    };

    // The file names a SQLite database; --memory replaces it.
    let config = write_config(format!(
        "kind = \"sqlite\"\nsqlite_path = '{}'\n",
        from_file.display()
    ));
    let config = config.to_str().unwrap();
    serves(&dir, &["--config", config, "--memory"], &[]);
    assert!(
        !from_file.exists(),
        "--memory did not replace the file's database"
    );

    // ...and so does Postgres, which here is refused at once, and not opened.
    let output = exits(
        &dir,
        &[
            "--config",
            config,
            "--postgres",
            UNUSABLE_POSTGRES,
            "--bind",
            "127.0.0.1:0",
        ],
    );
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(!said.contains("pass only one"), "{said}");
    assert!(
        !from_file.exists(),
        "--postgres did not replace the file's database"
    );

    // The file names a database in memory; --sqlite replaces it.
    let config = write_config("kind = \"memory\"\n".to_string());
    serves(
        &dir,
        &[
            "--config",
            config.to_str().unwrap(),
            "--sqlite",
            from_flag.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        from_flag.exists(),
        "--sqlite did not replace the file's database"
    );

    // The environment names a Postgres that cannot be used; --sqlite and --memory replace it.
    let postgres = [("REFHIR_POSTGRES_URL", UNUSABLE_POSTGRES)];
    serves(&dir, &["--sqlite", from_env.to_str().unwrap()], &postgres);
    assert!(
        from_env.exists(),
        "--sqlite did not replace the environment's database"
    );
    serves(&dir, &["--memory"], &postgres);
}

/// The setting reaches the server the binary starts: with a page of 2, a search that names no
/// `_count` returns two of three patients and a `next` link, and one that names it gets what it
/// asked for.
#[test]
fn the_default_page_size_setting_is_the_page_of_a_search_that_names_no_count() {
    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = Scratch::new("cli-page");
    let bind = format!("127.0.0.1:{}", free_port());
    let package = concat!(env!("CARGO_MANIFEST_DIR"), "/../fhir/fixtures/minir4");
    let _server = Stop(start(
        &dir,
        &["--memory", "--bind", &bind, "--package", package],
        &[("REFHIR_DEFAULT_PAGE_SIZE", "2")],
        Stdio::null(),
        Stdio::null(),
    ));
    let base = format!("http://{bind}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while ureq::get(&format!("{base}/readyz")).call().is_err() {
        assert!(Instant::now() < deadline, "the server was not ready in 30s");
        std::thread::sleep(Duration::from_millis(100));
    }
    for family in ["A", "B", "C"] {
        ureq::post(&format!("{base}/Patient"))
            .set("content-type", "application/fhir+json")
            .send_string(&format!(
                r#"{{"resourceType":"Patient","name":[{{"family":"{family}"}}]}}"#
            ))
            .unwrap();
    }
    let search = |query: &str| -> serde_json::Value {
        ureq::get(&format!("{base}/Patient{query}"))
            .call()
            .unwrap()
            .into_string()
            .map(|body| serde_json::from_str(&body).unwrap())
            .unwrap()
    };
    let page = search("");
    assert_eq!(page["entry"].as_array().unwrap().len(), 2, "{page}");
    assert_eq!(page["total"], 3);
    assert!(page["link"]
        .as_array()
        .unwrap()
        .iter()
        .any(|link| link["relation"] == "next"));
    assert_eq!(search("?_count=3")["entry"].as_array().unwrap().len(), 3);
}

/// Without SMART, a server that other machines can reach starts only when something says who gets
/// through. A gateway token is that by itself; one that could be guessed is not.
#[test]
fn a_gateway_token_lets_a_server_without_smart_listen_on_every_address() {
    const TOKEN: &str = "a-token-only-the-gateway-has";
    let dir = Scratch::new("cli-gateway");
    let bind = format!("0.0.0.0:{}", free_port());
    let config = |tokens: &str| {
        let file = dir.join("refhir.toml");
        std::fs::write(&file, format!("[server]\n{tokens}\n")).unwrap();
        file.display().to_string()
    };
    for (settings, said) in [
        ("", "gateway_tokens"),
        ("gateway_tokens = []", "gateway_tokens"),
        (
            "gateway_tokens = [\"guess-me\"]",
            "gateway token 1 is shorter than 16 characters",
        ),
        // Allowed by the network or not, a token that is no use is a mistake.
        (
            "allow_unauthenticated = true\ngateway_tokens = [\"guess-me\"]",
            "gateway token 1 is shorter than 16 characters",
        ),
    ] {
        let args = ["--config", &config(settings), "--memory", "--bind", &bind];
        let output = exits(&dir, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{settings}: {stderr}");
        assert!(stderr.contains(said), "{settings}: {stderr}");
        assert!(!stderr.contains("guess-me"), "{settings}: {stderr}");
    }
    let settings = config(&format!("gateway_tokens = [\"{TOKEN}\"]"));
    let log = dir.join("open.log");
    let file = std::fs::File::create(&log).unwrap();
    let mut server = start(
        &dir,
        &["--config", &settings, "--memory", "--bind", &bind],
        &[],
        Stdio::from(file.try_clone().unwrap()),
        Stdio::from(file),
    );
    let base = format!("http://127.0.0.1:{}", bind.rsplit(':').next().unwrap());
    let status = |path: &str, token: Option<&str>| {
        let mut request = ureq::get(&format!("{base}{path}")).timeout(Duration::from_secs(2));
        if let Some(token) = token {
            request = request.set(refhir_server::GATEWAY_HEADER, token);
        }
        match request.call() {
            Ok(response) => response.status(),
            Err(ureq::Error::Status(status, _)) => status,
            Err(_) => 0,
        }
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while status("/readyz", None) != 200 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let answers = (
        status("/readyz", None),
        status("/metadata", None),
        status("/metadata", Some("not-the-token-of-the-gateway")),
        status("/metadata", Some(TOKEN)),
    );
    let _ = server.kill();
    let _ = server.wait();
    let log = std::fs::read_to_string(&log).unwrap();
    assert_eq!(answers, (200, 401, 401, 200), "{log}");
    assert!(!log.contains(TOKEN), "{log}");
    assert!(log.contains("without a right gateway token"), "{log}");
}

/// Runs `refhir` with `env` until it exits, and returns what it wrote to stderr.
fn refused(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let mut child = start(dir, args, env, Stdio::null(), Stdio::piped());
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`refhir {}` was still running", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{args:?}");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A host of many tenants on an address other machines reach used to start without SMART and
/// serve every tenant made without it open, with no refusal and no warning.
#[test]
fn a_host_of_tenants_without_smart_elsewhere_is_refused_unless_allowed() {
    let dir = Scratch::new("cli-host-open");
    let args = [
        "--all-tenants",
        "--postgres",
        UNUSABLE_POSTGRES,
        "--bind",
        "0.0.0.0:0",
    ];
    let said = refused(&dir, &args, &[]);
    assert!(
        said.contains("a tenant created without SMART") && said.contains("allow_unauthenticated"),
        "{said}"
    );
    // Allowed, it goes on, and stops at the database it cannot use.
    let said = refused(
        &dir,
        &args,
        &[
            ("REFHIR_ALLOW_UNAUTHENTICATED", "1"),
            (
                "REFHIR_SIGNING_KEY_PASSPHRASE",
                "a passphrase for this test",
            ),
        ],
    );
    assert!(!said.contains("allow_unauthenticated"), "{said}");
}

/// SMART on an address other machines reach stored its signing key unencrypted, with a warning.
#[test]
fn smart_elsewhere_without_a_signing_key_passphrase_is_refused_unless_allowed() {
    let dir = Scratch::new("cli-passphrase");
    let args = [
        "--memory",
        "--smart",
        "--smart-demo-login",
        "--public-url",
        "https://refhir.example",
        "--bind",
        "0.0.0.0:0",
    ];
    let said = refused(&dir, &args, &[]);
    assert!(said.contains("REFHIR_SIGNING_KEY_PASSPHRASE"), "{said}");
    assert!(said.contains("allow_unencrypted_signing_key"), "{said}");
    // With either, the next check speaks: demo login is for loopback.
    for env in [
        ("REFHIR_ALLOW_UNENCRYPTED_SIGNING_KEY", "1"),
        (
            "REFHIR_SIGNING_KEY_PASSPHRASE",
            "a passphrase for this test",
        ),
    ] {
        let said = refused(&dir, &args, &[env]);
        assert!(
            !said.contains("REFHIR_SIGNING_KEY_PASSPHRASE"),
            "{env:?}: {said}"
        );
        assert!(said.contains("demo login"), "{env:?}: {said}");
    }
    // The passphrase may come from a file.
    let file = dir.join("passphrase");
    std::fs::write(&file, "a passphrase for this test\n").unwrap();
    let said = refused(
        &dir,
        &args,
        &[("REFHIR_SIGNING_KEY_PASSPHRASE_FILE", file.to_str().unwrap())],
    );
    assert!(said.contains("demo login"), "{said}");
}

/// A misspelt setting under [smart.oidc] was ignored, and left sign-in open to every account the
/// provider has.
#[test]
fn a_misspelt_sign_in_restriction_is_refused() {
    let dir = Scratch::new("cli-oidc-typo");
    let config = dir.join("refhir.toml");
    std::fs::write(
        &config,
        "[smart]\nenabled = true\n[smart.oidc]\nissuer = \"https://idp.example\"\n\
         client_id = \"refhir\"\nallowed_email_domain = [\"example.com\"]\n",
    )
    .unwrap();
    let said = refused(
        &dir,
        &["--config", config.to_str().unwrap(), "--memory"],
        &[],
    );
    assert!(
        said.contains("unknown field `allowed_email_domain`"),
        "{said}"
    );

    // A provider named while SMART is off protects nothing.
    std::fs::write(
        &config,
        "[smart.oidc]\nissuer = \"https://idp.example\"\nclient_id = \"refhir\"\n",
    )
    .unwrap();
    let said = refused(
        &dir,
        &["--config", config.to_str().unwrap(), "--memory"],
        &[],
    );
    assert!(said.contains("SMART is off"), "{said}");
}

/// Proxy hops with no proxy networks let a client that connects directly choose its address.
#[test]
fn proxy_hops_without_proxy_networks_elsewhere_are_refused() {
    let dir = Scratch::new("cli-proxy");
    let config = dir.join("refhir.toml");
    std::fs::write(&config, "[server]\ntrusted_proxy_hops = 1\n").unwrap();
    let said = refused(
        &dir,
        &[
            "--config",
            config.to_str().unwrap(),
            "--memory",
            "--bind",
            "0.0.0.0:0",
        ],
        &[("REFHIR_ALLOW_UNAUTHENTICATED", "1")],
    );
    assert!(said.contains("trusted_proxy_peers"), "{said}");
}

/// A secret on the command line shows in the process list; a `--...-file` flag reads it instead.
#[test]
fn secrets_can_be_read_from_files_named_on_the_command_line() {
    let dir = Scratch::new("cli-secret-files");
    let url = dir.join("postgres-url");
    std::fs::write(&url, format!("{UNUSABLE_POSTGRES}\n")).unwrap();
    let said = refused(
        &dir,
        &[
            "--postgres-file",
            url.to_str().unwrap(),
            "--bind",
            "127.0.0.1:0",
        ],
        &[],
    );
    assert!(
        said.contains("connection string"),
        "the file was not used: {said}"
    );

    let missing = dir.join("missing");
    for flag in [
        "--postgres-file",
        "--smart-dcr-token-file",
        "--smart-confidential-secret-file",
    ] {
        let said = refused(&dir, &[flag, missing.to_str().unwrap()], &[]);
        assert!(
            said.contains(flag) && said.contains("cannot read"),
            "{said}"
        );
    }
    // The file flag names a database as --postgres does.
    let said = refused(
        &dir,
        &["--memory", "--postgres-file", url.to_str().unwrap()],
        &[],
    );
    assert_eq!(said, format!("refhir: {ONE_DATABASE}\n"));
}
