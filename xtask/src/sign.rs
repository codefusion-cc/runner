//! How `cargo xtask build` signs the release binary on macOS.
//!
//! Ad hoc by default, as before. macOS keeps a privacy grant (Full Disk Access, Removable Volumes) for a program
//! signed ad hoc by its hash, so each build the Runner installs asks again, and only at the Mac's screen. A host that
//! keeps a code-signing identity of its own names it in `~/.config/codefusion-runner/signing.json`; every build is
//! then signed with that identity and [`IDENTIFIER`], and one grant holds across updates:
//!
//! ```json
//! {"identity": "<certificate name or SHA-1>", "keychain": "/path/to.keychain-db",
//!  "keychain_password_file": "/path/to/password"}
//! ```
//!
//! `keychain` and `keychain_password_file` are optional: a keychain that is already unlocked needs no password. A
//! file that is there but cannot be read or used fails the build: falling back to ad hoc would bring the prompts back
//! without a word.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Result;

/// The identifier a binary signed with the host's identity carries, the same in every build.
pub const IDENTIFIER: &str = "cc.codefusion.runner";

/// Where a host names its identity, below `$HOME`.
const CONFIG: &str = ".config/codefusion-runner/signing.json";

/// The host's own code-signing identity.
#[derive(Debug, PartialEq, Eq)]
pub struct Identity {
    /// The certificate's name or SHA-1, as `codesign --sign` takes it.
    pub identity: String,
    /// The keychain that holds it, when not one of the user's search list.
    pub keychain: Option<PathBuf>,
    /// A file that holds the keychain's password, to unlock it before signing.
    pub keychain_password_file: Option<PathBuf>,
}

/// The identity `home`'s config names, or `None` when there is no config: the binary is then signed ad hoc.
pub fn identity_of(home: Option<&Path>) -> Result<Option<Identity>> {
    let Some(path) = home.map(|home| home.join(CONFIG)) else {
        return Ok(None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display()).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display()).into()),
    }
}

/// The config's identity. Every field is a string; an unknown one is a mistake (a misspelt key would otherwise
/// leave the keychain locked or unnamed).
pub fn parse(text: &str) -> std::result::Result<Identity, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let object = value.as_object().ok_or("is not a JSON object")?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !["identity", "keychain", "keychain_password_file"].contains(&key.as_str()))
    {
        return Err(format!("unknown field `{unknown}`"));
    }
    let text_of = |name: &str| -> std::result::Result<Option<String>, String> {
        match object.get(name) {
            None => Ok(None),
            Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
            Some(_) => Err(format!("`{name}` is not a non-empty string")),
        }
    };
    let identity = text_of("identity")?.ok_or("names no `identity`")?;
    let keychain = text_of("keychain")?.map(PathBuf::from);
    let keychain_password_file = text_of("keychain_password_file")?.map(PathBuf::from);
    if keychain_password_file.is_some() && keychain.is_none() {
        return Err("`keychain_password_file` without `keychain`".into());
    }
    Ok(Identity {
        identity,
        keychain,
        keychain_password_file,
    })
}

/// `codesign`'s arguments for `binary` with `entitlements`: ad hoc without an identity, exactly as the build always
/// signed; with one, its identity, keychain and [`IDENTIFIER`].
pub fn codesign_args(identity: Option<&Identity>, entitlements: &Path, binary: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--force".into(), "--sign".into()];
    match identity {
        None => args.push("-".into()),
        Some(identity) => {
            args.push(identity.identity.clone().into());
            args.extend(["--identifier".into(), IDENTIFIER.into()]);
            if let Some(keychain) = &identity.keychain {
                args.extend(["--keychain".into(), keychain.clone().into_os_string()]);
            }
            // No time stamp server: the build runs on hosts that may not reach Apple's, and a self-signed identity
            // gains nothing from one.
            args.push("--timestamp=none".into());
        }
    }
    args.extend([
        "--entitlements".into(),
        entitlements.as_os_str().to_owned(),
        binary.as_os_str().to_owned(),
    ]);
    args
}

/// Signs `binary`, after unlocking the identity's keychain when it names a password file. Says how it signed.
pub fn sign(identity: Option<&Identity>, entitlements: &Path, binary: &Path) -> Result<&'static str> {
    if let Some(identity) = identity {
        unlock(identity)?;
    }
    crate::run_command(Command::new("codesign").args(codesign_args(identity, entitlements, binary)))?;
    Ok(match identity {
        None => "ad hoc signed",
        Some(_) => "signed with the host's identity",
    })
}

fn unlock(identity: &Identity) -> Result<()> {
    let (Some(keychain), Some(file)) = (&identity.keychain, &identity.keychain_password_file) else {
        return Ok(());
    };
    let password = std::fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))?;
    let password = password.trim_end_matches(['\r', '\n']);
    let status = Command::new("security")
        .arg("unlock-keychain")
        .arg("-p")
        .arg(password)
        .arg(keychain)
        .status()?;
    // Not `run_command`: its error prints the command, and the command holds the password.
    if status.success() {
        Ok(())
    } else {
        Err(unlock_failed(keychain, status).into())
    }
}

fn unlock_failed(keychain: &Path, status: std::process::ExitStatus) -> String {
    format!("{} could not be unlocked ({status})", keychain.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|arg| arg.to_str().expect("utf-8")).collect()
    }

    #[test]
    fn without_an_identity_the_build_signs_ad_hoc_exactly_as_before() {
        let args = codesign_args(None, Path::new("e.plist"), Path::new("bin/codefusion-runner"));
        assert_eq!(
            strings(&args),
            [
                "--force",
                "--sign",
                "-",
                "--entitlements",
                "e.plist",
                "bin/codefusion-runner"
            ]
        );
    }

    #[test]
    fn a_host_without_a_config_or_a_home_signs_ad_hoc() {
        let home = tempfile::tempdir().expect("home");
        assert_eq!(identity_of(Some(home.path())).expect("no config"), None);
        assert_eq!(identity_of(None).expect("no home"), None);
    }

    #[test]
    fn an_identity_signs_with_it_the_fixed_identifier_and_the_entitlements() {
        let identity =
            parse(r#"{"identity": "Host Signing", "keychain": "/k/signing.keychain-db"}"#).expect("parses");
        let args = codesign_args(Some(&identity), Path::new("e.plist"), Path::new("bin/r"));
        assert_eq!(
            strings(&args),
            [
                "--force",
                "--sign",
                "Host Signing",
                "--identifier",
                "cc.codefusion.runner",
                "--keychain",
                "/k/signing.keychain-db",
                "--timestamp=none",
                "--entitlements",
                "e.plist",
                "bin/r"
            ]
        );
    }

    #[test]
    fn an_identity_alone_leaves_the_keychain_to_the_search_list() {
        let identity = parse(r#"{"identity": "0123456789ABCDEF0123456789ABCDEF01234567"}"#).expect("parses");
        assert_eq!(identity.keychain, None);
        let args = codesign_args(Some(&identity), Path::new("e"), Path::new("b"));
        assert!(!strings(&args).contains(&"--keychain"), "{args:?}");
    }

    #[test]
    fn the_config_is_read_from_home() {
        let home = tempfile::tempdir().expect("home");
        let folder = home.path().join(".config/codefusion-runner");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(
            folder.join("signing.json"),
            r#"{"identity": "Host Signing", "keychain": "/k", "keychain_password_file": "/p"}"#,
        )
        .expect("config");
        assert_eq!(
            identity_of(Some(home.path())).expect("reads"),
            Some(Identity {
                identity: "Host Signing".into(),
                keychain: Some("/k".into()),
                keychain_password_file: Some("/p".into()),
            })
        );
    }

    #[test]
    fn a_config_that_cannot_be_used_fails_the_build_instead_of_signing_ad_hoc() {
        let home = tempfile::tempdir().expect("home");
        let folder = home.path().join(".config/codefusion-runner");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("signing.json"), "{").expect("config");
        let error = identity_of(Some(home.path()))
            .expect_err("broken config")
            .to_string();
        assert!(error.contains("signing.json"), "{error}");
    }

    #[test]
    fn bad_configs_are_refused_with_why() {
        for (text, why) in [
            ("[]", "is not a JSON object"),
            ("{}", "names no `identity`"),
            (r#"{"identity": ""}"#, "`identity` is not a non-empty string"),
            (r#"{"identity": "  "}"#, "`identity` is not a non-empty string"),
            (r#"{"identity": 7}"#, "`identity` is not a non-empty string"),
            (
                r#"{"identity": "x", "keychian": "/k"}"#,
                "unknown field `keychian`",
            ),
            (
                r#"{"identity": "x", "keychain": null}"#,
                "`keychain` is not a non-empty string",
            ),
            (
                r#"{"identity": "x", "keychain_password_file": "/p"}"#,
                "`keychain_password_file` without `keychain`",
            ),
        ] {
            assert_eq!(parse(text).expect_err(text), why, "{text}");
        }
    }

    #[test]
    fn unicode_and_long_identity_names_pass_through_whole() {
        let name = format!("Złota Kuźnia {}", "x".repeat(300));
        let identity = parse(&serde_json::json!({ "identity": name }).to_string()).expect("parses");
        assert_eq!(identity.identity, name);
        let args = codesign_args(Some(&identity), Path::new("e"), Path::new("b"));
        assert_eq!(args[2], OsString::from(name));
    }

    /// The fallback on a real binary: what `codesign` leaves is an ad hoc signature with the entitlement the Runner's
    /// `fit` check asks for, as every build before this change had.
    #[cfg(target_os = "macos")]
    #[test]
    fn without_a_config_a_real_build_ends_ad_hoc_signed_with_the_entitlement() {
        let folder = tempfile::tempdir().expect("folder");
        let binary = folder.path().join("program");
        std::fs::copy("/bin/echo", &binary).expect("a program to sign");
        let entitlements = Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/runner/runner.entitlements");
        let home = tempfile::tempdir().expect("home");
        let identity = identity_of(Some(home.path())).expect("no config");
        assert_eq!(
            sign(identity.as_ref(), &entitlements, &binary).expect("signs"),
            "ad hoc signed"
        );
        let shown = Command::new("codesign")
            .arg("-dv")
            .arg(&binary)
            .output()
            .expect("codesign -dv");
        assert!(
            String::from_utf8_lossy(&shown.stderr).contains("Signature=adhoc"),
            "{shown:?}"
        );
        let xml = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(&binary)
            .output()
            .expect("codesign -d --entitlements");
        assert!(
            String::from_utf8_lossy(&xml.stdout).contains("com.apple.security.virtualization"),
            "{xml:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_unlock_fails_the_build_and_never_says_the_password() {
        let folder = tempfile::tempdir().expect("folder");
        let file = folder.path().join("password");
        std::fs::write(&file, "never-in-a-log-7f3c\n").expect("password");
        let identity = Identity {
            identity: "Host Signing".into(),
            keychain: Some(folder.path().join("missing.keychain-db")),
            keychain_password_file: Some(file),
        };
        let error = sign(Some(&identity), Path::new("e"), &folder.path().join("b"))
            .expect_err("no such keychain")
            .to_string();
        assert!(
            error.contains("missing.keychain-db could not be unlocked"),
            "{error}"
        );
        assert!(!error.contains("never-in-a-log"), "{error}");
    }

    #[test]
    fn a_missing_password_file_fails_the_build() {
        let identity = Identity {
            identity: "Host Signing".into(),
            keychain: Some("/k".into()),
            keychain_password_file: Some("/no/such/password-file".into()),
        };
        let error = sign(Some(&identity), Path::new("e"), Path::new("b"))
            .expect_err("no file")
            .to_string();
        assert!(error.starts_with("/no/such/password-file: "), "{error}");
    }
}
