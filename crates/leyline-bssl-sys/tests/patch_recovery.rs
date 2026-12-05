#[allow(
    dead_code,
    reason = "build script module exports helpers unused by this test"
)]
#[path = "../build/patch.rs"]
mod patch;

#[cfg(unix)]
#[test]
fn failed_patch_write_rolls_back_and_succeeds_after_fixing_permissions() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("leyline-bssl-patch-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    let file_a = dir.join("a.txt");
    let file_b = dir.join("b.txt");
    fs::write(&file_a, "alpha\n").expect("write a");
    fs::write(&file_b, "beta\n").expect("write b");

    let patch_file = dir.join("0001-test.patch");
    fs::write(
        &patch_file,
        "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-alpha\n+ALPHA\n\
         --- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-beta\n+BETA\n",
    )
    .expect("write patch");

    fs::set_permissions(&file_b, fs::Permissions::from_mode(0o444)).expect("chmod b 0444");
    let err = patch::apply_files(&dir, std::slice::from_ref(&patch_file), 1)
        .expect_err("write to read-only file_b must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err:?}");
    assert_eq!(
        fs::read_to_string(&file_a).expect("read a"),
        "alpha\n",
        "file_a must be rolled back after file_b write failure"
    );

    fs::set_permissions(&file_b, fs::Permissions::from_mode(0o644)).expect("chmod b 0644");
    patch::apply_files(&dir, std::slice::from_ref(&patch_file), 1)
        .expect("retry succeeds cleanly without manual repair");
    assert_eq!(fs::read_to_string(&file_a).expect("read a"), "ALPHA\n");
    assert_eq!(fs::read_to_string(&file_b).expect("read b"), "BETA\n");

    let _ = fs::remove_dir_all(&dir);
}
