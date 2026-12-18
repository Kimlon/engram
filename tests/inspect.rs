use engram::{
    config::Config,
    inspect::{snapshot, Check},
};
use std::fs;

#[test]
fn manifest_is_local_literal_and_changes_take_effect_without_builds() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::default();
    let cwd = dir.path().to_str().unwrap();
    let path = dir.path().join("Cargo.toml");
    assert!(snapshot(&cfg, cwd).is_none());
    fs::write(
        &path,
        "[package]\nname='test'\nversion = \"1.4.5\" # note\n[dependencies.n]\nversion='0.0.1'",
    )
    .unwrap();
    assert_eq!(
        snapshot(&cfg, cwd).unwrap().version.as_deref(),
        Some("1.4.5")
    );
    let check = Check::Version("1.4.5".into());
    assert_eq!(check.verify(&cfg, cwd), Some(true));
    fs::write(&path, "[package]\nversion='2.0.0'").unwrap();
    assert_eq!(check.verify(&cfg, cwd), Some(false));
    fs::write(
        &path,
        "[package]\nversion.workspace=true\n[dependencies.fake]\nversion='1.4.5'",
    )
    .unwrap();
    assert_eq!(check.verify(&cfg, cwd), None);
    fs::remove_file(path).unwrap();
    fs::write(dir.path().join("package.json"), r#"{"version":"1.4.5"}"#).unwrap();
    assert_eq!(check.verify(&cfg, cwd), Some(true));
    assert_eq!(
        Check::File("package.json".into()).verify(&cfg, cwd),
        Some(true)
    );
    assert_eq!(Check::File("missing".into()).verify(&cfg, cwd), Some(false));
    assert!(Check::Commit("--help".into()).validate().is_err());
    assert!(Check::Commit("1a4d3af".into()).validate().is_ok());
    for path in [
        "../x",
        "/absolute",
        "c:/bad",
        "file\ny",
        "x/../../outside",
        "a\\b",
    ] {
        assert!(Check::File(path.into()).validate().is_err());
    }
}

#[cfg(unix)]
#[test]
fn refuses_manifest_and_file_escape() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(dir.path().join("package.json"), r#"{"version":"1.2.3"}"#).unwrap();
    std::os::unix::fs::symlink("../package.json", sub.join("package.json")).unwrap();
    let cwd = sub.to_str().unwrap();
    assert!(snapshot(&Config::default(), cwd).is_none());
    assert_eq!(
        Check::File("package.json".into()).verify(&Config::default(), cwd),
        None
    );
}
