use std::process::Command;

fn run(arg: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_stask"))
        .arg(arg)
        .output()
        .unwrap()
}

// Tests the help flag end to end.
// Given: the stask binary
// When: it runs with --help and with -h
// Then: both exit successfully, print the usage line and the mcp
//       subcommand on stdout, and print nothing on stderr
#[test]
fn help_prints_usage_and_succeeds() {
    for arg in ["--help", "-h"] {
        let output = run(arg);
        let stdout = String::from_utf8(output.stdout).unwrap();

        assert!(output.status.success(), "{arg}");
        assert!(stdout.contains("Usage: stask"), "{arg}: {stdout}");
        assert!(stdout.contains("mcp"), "{arg}: {stdout}");
        assert!(output.stderr.is_empty(), "{arg}");
    }
}

// Tests the version flag end to end.
// Given: the stask binary
// When: it runs with --version and with -V
// Then: both exit successfully and print exactly "stask <version>"
#[test]
fn version_prints_the_package_version() {
    for arg in ["--version", "-V"] {
        let output = run(arg);

        assert!(output.status.success(), "{arg}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("stask {}\n", env!("CARGO_PKG_VERSION")),
            "{arg}"
        );
    }
}
