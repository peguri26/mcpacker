#![cfg(unix)]

// Exercise the command boundary with local SSH/SCP stand-ins; no network,
// real remote host, credentials, or user files are involved.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn deploy_resolves_remote_home_and_propagates_remote_start_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let instance = root.join("instance");
    let bin = root.join("bin");
    let home = root.join("home");
    let tmpdir = root.join("tmp");
    for dir in [&instance, &bin, &home, &tmpdir] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        instance.join("mcv.toml"),
        "[instance]\nname = \"test\"\nminecraft = \"1.21.1\"\nloader = \"none\"\n",
    )
    .unwrap();
    fs::write(
        instance.join("mcv.lock"),
        "version = 1\n[minecraft]\nid = \"1.21.1\"\nsha1 = \"\"\n",
    )
    .unwrap();

    executable(
        &bin.join("ssh"),
        r#"#!/bin/sh
if [ "${CURSEFORGE_API_KEY+x}" = x ]; then exit 91; fi
previous=""
last=""
for arg do previous="$last"; last="$arg"; done
printf '%s\n' "ssh-target=$previous" "$last" >> "$FIXTURE_LOG"
case "$last" in
  *'mcvx init'*) exit 9 ;;
esac
exit 0
"#,
    );
    executable(
        &bin.join("scp"),
        r#"#!/bin/sh
if [ "${CURSEFORGE_API_KEY+x}" = x ]; then exit 91; fi
previous=""
last=""
for arg do previous="$last"; last="$arg"; done
test -f "$previous" || exit 92
test "$1" = "-s" || exit 93
printf '%s\n' "$last" >> "$FIXTURE_LOG"
exit 0
"#,
    );

    let log = root.join("commands.log");
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mcvx"))
            .arg("deploy")
            .args(args)
            .current_dir(&instance)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", &home)
            .env("TMPDIR", &tmpdir)
            .env("FIXTURE_LOG", &log)
            .env("CURSEFORGE_API_KEY", "dummy-key-not-for-remote")
            .output()
            .unwrap()
    };
    let output = invoke(&["user@example.invalid", "--run", "--agree-eula"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("remote init/launch failed"), "{stderr}");
    let commands = fs::read_to_string(&log).unwrap();
    assert!(commands.contains("mkdir -p \"$HOME\"/'mc-server'"));
    assert!(commands.contains("user@example.invalid:./mc-server/.mcv-deploy-"));
    assert!(commands.contains("tar -xzf \"$HOME\"/'mc-server'/.mcv-deploy-"));
    assert!(commands.contains("cd \"$HOME\"/'mc-server' && mcvx init --agree-eula"));
    assert!(!commands.contains("dummy-key-not-for-remote"));
    assert_eq!(fs::read_dir(&tmpdir).unwrap().count(), 0);

    // These all fail *before* invoking either transport or creating temporary files.
    for args in [
        vec!["user@example.invalid", "--remote-dir", "~//outside"],
        vec!["user@example.invalid", "--remote-dir", "~/first//second"],
        vec!["user@example.invalid", "--remote-dir", "~/../outside"],
        vec![
            "user@example.invalid",
            "--remote-dir",
            "relative/../outside",
        ],
        vec!["user@example.invalid:70000", "--port", "22"],
        vec!["user@example.invalid:0", "--port", "22"],
        vec!["user@example.invalid:2222", "--port", "22"],
        vec!["user@example.invalid:bad:path"],
        vec!["user@example.invalid:"],
        vec!["user@2001:db8::1"],
        vec!["user@[2001:db8::1"],
        vec!["foo;bar"],
        vec!["foo$(bar)"],
        vec!["user@-foo"],
        vec!["bad;user@example.invalid"],
        vec!["bad$(user)@[2001:db8::1]"],
    ] {
        let failed = invoke(&args);
        assert!(!failed.status.success(), "unexpected success: {args:?}");
        assert_eq!(fs::read_to_string(&log).unwrap(), commands);
        assert_eq!(fs::read_dir(&tmpdir).unwrap().count(), 0);
    }

    let ipv6 = invoke(&["user@[2001:db8::1]:2222", "--remote-dir", "~/my folder"]);
    assert!(
        ipv6.status.success(),
        "{}",
        String::from_utf8_lossy(&ipv6.stderr)
    );
    let ipv6_commands = fs::read_to_string(&log).unwrap();
    assert!(ipv6_commands.contains("ssh-target=user@2001:db8::1"));
    assert!(ipv6_commands.contains("mkdir -p \"$HOME\"/'my folder'"));
    assert!(ipv6_commands.contains("user@[2001:db8::1]:./my folder/.mcv-deploy-"));

    for (specified, expected_shell, expected_scp) in [
        (
            "~/~foo",
            "mkdir -p \"$HOME\"/'~foo'",
            "user@example.invalid:./~foo/.mcv-deploy-",
        ),
        (
            "O'Brien folder",
            "mkdir -p \"$HOME\"/'O'\\''Brien folder'",
            "user@example.invalid:./O'Brien folder/.mcv-deploy-",
        ),
    ] {
        let result = invoke(&["user@example.invalid", "--remote-dir", specified]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let commands = fs::read_to_string(&log).unwrap();
        assert!(commands.contains(expected_shell), "{commands}");
        assert!(commands.contains(expected_scp), "{commands}");
    }
    assert_eq!(fs::read_dir(&tmpdir).unwrap().count(), 0);
}
