//! A successful exit alone never counts as passing tests.

use std::path::Path;
use std::process::{Command, Output};

fn count_tests(kind: &str, summary: &str) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("graders/expect_tests.py");
    Command::new("python3")
        .arg(script)
        .args([kind, "2", "--", "printf", "%s", summary])
        .output()
        .unwrap()
}

#[test]
fn missing_or_insufficient_test_summaries_fail_even_on_exit_zero() {
    for (kind, valid, short) in [
        (
            "unittest",
            "Ran 2 tests in 0s\nOK\n",
            "Ran 2 tests in 0s\nOK (skipped=1)\n",
        ),
        (
            "node",
            "# tests 2\n# pass 2\n",
            "# tests 2\n# pass 1\n# skipped 1\n",
        ),
        (
            "cargo",
            "test result: ok. 2 passed; 0 failed; 0 ignored;\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored;\n",
        ),
    ] {
        let enough = count_tests(kind, valid);
        assert!(enough.status.success(), "{kind}: {:?}", enough.stderr);
        let absent = count_tests(kind, "");
        assert!(!absent.status.success(), "{kind}: missing summary");
        let insufficient = count_tests(kind, short);
        assert!(!insufficient.status.success(), "{kind}: insufficient tests");
        let diagnostics = String::from_utf8(insufficient.stderr).unwrap();
        assert!(diagnostics.contains("expected at least 2"), "{diagnostics}");
    }
}
