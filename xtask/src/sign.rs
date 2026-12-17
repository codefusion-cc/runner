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
//! `keychain` and `keychain_password_file` are optional: a keychain that is already unlocked needs no password. The
//! password file is this user's alone (mode 0600). A locked keychain is unlocked just for each `codesign` and locked
//! again right after, so a build that is killed midway leaves it locked. A file that is there but cannot be read or
//! used fails the build: falling back to ad hoc would bring the prompts back without a word.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use cf_secret::Secret;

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
            Some(serde_json::Value::String(text)) if !text.trim().is_empty() => {
                if text.trim() != text {
                    Err(format!("`{name}` has spaces around it"))
                } else if text.starts_with('-') {
                    // `codesign --sign -` signs ad hoc: the prompts would come back with the build saying otherwise.
                    Err(format!("`{name}` starts with `-`"))
                } else {
                    Ok(Some(text.clone()))
                }
            }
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

/// What signs the build: ad hoc, or the host's identity.
#[derive(Debug)]
pub struct Signer {
    identity: Option<Identity>,
    password: Option<Secret<String>>,
}

impl Signer {
    /// The signer `home`'s config names, tried on a copy of `/bin/echo` in `scratch`: a config, password or key that
    /// cannot sign shows here, before the long build, not after it.
    pub fn prepare(home: Option<&Path>, entitlements: &Path, scratch: &Path) -> Result<Signer> {
        let identity = identity_of(home)?;
        let password = match identity
            .as_ref()
            .and_then(|identity| identity.keychain_password_file.as_deref())
        {
            Some(file) => Some(password_in(file)?),
            None => None,
        };
        let signer = Signer { identity, password };
        let Some(identity) = &signer.identity else {
            return Ok(signer);
        };
        std::fs::create_dir_all(scratch).map_err(|error| format!("{}: {error}", scratch.display()))?;
        let check = scratch.join("signing-check");
        std::fs::copy("/bin/echo", &check).map_err(|error| format!("{}: {error}", check.display()))?;
        let tried = signer.sign(entitlements, &check);
        let _ = std::fs::remove_file(&check);
        tried.map_err(|error| {
            format!(
                "{error}; the identity `{}` cannot sign. Is it in the keychain, and does its key let codesign use it \
                 without asking (`security set-key-partition-list -S apple-tool:,apple: -s <keychain>`)?",
                identity.identity
            )
        })?;
        Ok(signer)
    }

    /// Signs `binary` with the entitlements, the keychain unlocked for just this. Says how it signed.
    pub fn sign(&self, entitlements: &Path, binary: &Path) -> Result<&'static str> {
        let _relock = self.open_keychain()?;
        crate::run_command(Command::new("codesign").args(codesign_args(
            self.identity.as_ref(),
            entitlements,
            binary,
        )))?;
        Ok(match self.identity {
            None => "ad hoc signed",
            Some(_) => "signed with the host's identity",
        })
    }

    /// Unlocks the named keychain when it is locked, returning what locks it again. One that is already unlocked
    /// stays as its user left it.
    fn open_keychain(&self) -> Result<Option<keychain::Relock>> {
        let Some(path) = self
            .identity
            .as_ref()
            .and_then(|identity| identity.keychain.as_deref())
        else {
            return Ok(None);
        };
        if keychain::unlocked(path)? {
            return Ok(None);
        }
        let Some(password) = &self.password else {
            // codesign would ask for the password in a dialog nobody answers, and the update would hang.
            return Err(format!(
                "{} is locked and the config names no `keychain_password_file`",
                path.display()
            )
            .into());
        };
        keychain::unlock(path, password.expose()).map(Some)
    }
}

/// The keychain password in `file`, which must be this user's alone.
fn password_in(file: &Path) -> Result<Secret<String>> {
    let failed = |why: String| format!("{}: {why}", file.display());
    let meta = std::fs::metadata(file).map_err(|error| failed(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(failed(format!("mode {mode:o} lets others read it; make it 0600")).into());
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let text = std::fs::read_to_string(file).map_err(|error| failed(error.to_string()))?;
    Ok(Secret::new(text.trim_end_matches(['\r', '\n']).to_owned()))
}

/// The keychain, through the Security framework in this process: the password goes on no command line, where the
/// host's other processes could read it, and no dialog or terminal prompt can make the build wait.
#[cfg(target_os = "macos")]
mod keychain {
    use std::ffi::{CString, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use security_framework::os::macos::keychain::SecKeychain;

    use crate::Result;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainOpen(path: *const std::ffi::c_char, keychain: *mut *mut c_void) -> i32;
        fn SecKeychainGetStatus(keychain: *mut c_void, status: *mut u32) -> i32;
        fn SecKeychainLock(keychain: *mut c_void) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: *mut c_void);
    }

    /// Locks the keychain again when dropped, on every way out of the signing, a panic included.
    pub struct Relock(PathBuf);

    impl Drop for Relock {
        fn drop(&mut self) {
            // A keychain that stays unlocked is no reason to fail a build that signed, but the update log says so.
            if let Err(error) = with_opened(&self.0, |opened| {
                // SAFETY: `opened` is a keychain reference that lives through the call.
                unsafe { SecKeychainLock(opened) }
            }) {
                eprintln!("{error}: the keychain could not be locked again");
            }
        }
    }

    pub fn unlocked(path: &Path) -> Result<bool> {
        const UNLOCKED: u32 = 1;
        let mut status = 0;
        with_opened(path, |opened| {
            // SAFETY: `opened` lives through the call and `status` is a valid out pointer.
            unsafe { SecKeychainGetStatus(opened, &mut status) }
        })?;
        Ok(status & UNLOCKED != 0)
    }

    pub fn unlock(path: &Path, password: &str) -> Result<Relock> {
        let _no_dialogs = SecKeychain::disable_user_interaction()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        SecKeychain::open(path)
            .and_then(|mut opened| opened.unlock(Some(password)))
            .map_err(|error| format!("{} could not be unlocked: {error}", path.display()))?;
        Ok(Relock(path.to_owned()))
    }

    /// Runs `call` on the keychain at `path`, opened for it and released after. A status other than 0 is an error.
    fn with_opened(path: &Path, call: impl FnOnce(*mut c_void) -> i32) -> Result<()> {
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mut opened = std::ptr::null_mut();
        // SAFETY: a NUL-terminated path and an out pointer that lives through the call.
        let status = unsafe { SecKeychainOpen(name.as_ptr(), &mut opened) };
        if status != 0 {
            return Err(format!(
                "{}: the keychain could not be opened (OSStatus {status})",
                path.display()
            )
            .into());
        }
        let status = call(opened);
        // SAFETY: `opened` came from SecKeychainOpen and is released once, here.
        unsafe { CFRelease(opened) };
        if status != 0 {
            return Err(format!("{}: OSStatus {status}", path.display()).into());
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    use std::path::Path;

    use crate::Result;

    pub struct Relock;

    pub fn unlocked(path: &Path) -> Result<bool> {
        Err(format!("{}: a keychain is read on macOS only", path.display()).into())
    }

    pub fn unlock(path: &Path, _password: &str) -> Result<Relock> {
        Err(format!("{}: a keychain is unlocked on macOS only", path.display()).into())
    }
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
            (r#"{"identity": "-"}"#, "`identity` starts with `-`"),
            (
                r#"{"identity": " Host Signing"}"#,
                "`identity` has spaces around it",
            ),
            (
                r#"{"identity": "x", "keychain": "-k"}"#,
                "`keychain` starts with `-`",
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
        let scratch = folder.path().join("scratch");
        let signer = Signer::prepare(Some(home.path()), &entitlements, &scratch).expect("ad hoc");
        assert!(!scratch.exists(), "ad hoc needs no check");
        assert_eq!(
            signer.sign(&entitlements, &binary).expect("signs"),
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

    /// A home whose config names `keychain`, unlocked with the password in `password`.
    #[cfg(target_os = "macos")]
    fn home_with(keychain: &Path, password: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("home");
        let file = home.path().join("password");
        cf_secret::replace_private(&file, password.as_bytes()).expect("password");
        let config = home.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().expect("folder")).expect("folder");
        let text = serde_json::json!({
            "identity": "Host Signing",
            "keychain": keychain,
            "keychain_password_file": file,
        });
        std::fs::write(config, text.to_string()).expect("config");
        home
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_that_cannot_be_opened_stops_the_build_before_it_starts_and_never_says_the_password() {
        let folder = tempfile::tempdir().expect("folder");
        let home = home_with(
            &folder.path().join("missing.keychain-db"),
            "never-in-a-log-7f3c\n",
        );
        let scratch = folder.path().join("scratch");
        let error = Signer::prepare(Some(home.path()), Path::new("e"), &scratch)
            .expect_err("no such keychain")
            .to_string();
        assert!(error.contains("missing.keychain-db: "), "{error}");
        assert!(error.contains("cannot sign"), "{error}");
        assert!(!error.contains("never-in-a-log"), "{error}");
        assert!(
            !scratch.join("signing-check").exists(),
            "the check copy is removed"
        );
    }

    #[test]
    fn a_password_file_others_can_read_is_refused() {
        let home = tempfile::tempdir().expect("home");
        let file = home.path().join("password");
        std::fs::write(&file, "pw").expect("password");
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o640)).expect("mode");
        let config = home.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().expect("folder")).expect("folder");
        let text =
            serde_json::json!({"identity": "Host Signing", "keychain": "/k", "keychain_password_file": file});
        std::fs::write(config, text.to_string()).expect("config");
        let error = Signer::prepare(Some(home.path()), Path::new("e"), Path::new("s"))
            .expect_err("readable by the group")
            .to_string();
        assert!(
            error.ends_with("password: mode 640 lets others read it; make it 0600"),
            "{error}"
        );
    }

    #[test]
    fn a_missing_password_file_stops_the_build_before_it_starts() {
        let home = tempfile::tempdir().expect("home");
        let config = home.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().expect("folder")).expect("folder");
        std::fs::write(
            config,
            r#"{"identity": "Host Signing", "keychain": "/k", "keychain_password_file": "/no/such/password-file"}"#,
        )
        .expect("config");
        let error = Signer::prepare(Some(home.path()), Path::new("e"), Path::new("s"))
            .expect_err("no file")
            .to_string();
        assert!(error.starts_with("/no/such/password-file: "), "{error}");
    }

    /// An identity the keychain does not hold fails at the start, with how to let codesign use a key.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_identity_that_cannot_sign_stops_the_build_before_it_starts() {
        let home = tempfile::tempdir().expect("home");
        let config = home.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().expect("folder")).expect("folder");
        std::fs::write(
            &config,
            r#"{"identity": "0123456789ABCDEF0123456789ABCDEF01234567"}"#,
        )
        .expect("config");
        let entitlements = Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/runner/runner.entitlements");
        let scratch = home.path().join("scratch");
        let error = Signer::prepare(Some(home.path()), &entitlements, &scratch)
            .expect_err("no such identity")
            .to_string();
        assert!(
            error.contains("the identity `0123456789ABCDEF0123456789ABCDEF01234567` cannot sign"),
            "{error}"
        );
        assert!(error.contains("set-key-partition-list"), "{error}");
        assert!(
            !scratch.join("signing-check").exists(),
            "the check copy is removed"
        );
    }

    /// Run by hand on a host with its identity set up (`cargo test -p xtask -- --ignored host_identity`): the build
    /// signs with the identity and the fixed identifier, leaves a keychain it unlocked locked again and one it found
    /// unlocked unlocked, and refuses a locked one it has no password for.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "needs the host's signing identity"]
    fn the_host_identity_signs_and_leaves_the_keychain_as_it_found_it() {
        let home = std::env::var_os("HOME").expect("HOME");
        let home = Path::new(&home);
        let identity = identity_of(Some(home))
            .expect("config")
            .expect("an identity on this host");
        let path = identity.keychain.clone().expect("its own keychain");
        let password = password_in(
            identity
                .keychain_password_file
                .as_deref()
                .expect("a password file"),
        )
        .expect("pw");
        let entitlements = Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/runner/runner.entitlements");
        let folder = tempfile::tempdir().expect("folder");
        let binary = folder.path().join("program");
        let build = |binary: &Path| {
            std::fs::copy("/bin/echo", binary).expect("a program to sign");
            let signer =
                Signer::prepare(Some(home), &entitlements, &folder.path().join("scratch")).expect("prepared");
            signer.sign(&entitlements, binary).expect("signs")
        };

        drop(keychain::unlock(&path, password.expose()).expect("unlocks"));
        assert!(!keychain::unlocked(&path).expect("status"), "locked to start");
        assert_eq!(build(&binary), "signed with the host's identity");
        assert!(
            !keychain::unlocked(&path).expect("status"),
            "locked again after the build"
        );
        let shown = Command::new("codesign")
            .arg("-dv")
            .arg(&binary)
            .output()
            .expect("codesign -dv");
        let shown = String::from_utf8_lossy(&shown.stderr);
        assert!(shown.contains(&format!("Identifier={IDENTIFIER}")), "{shown}");
        assert!(!shown.contains("Signature=adhoc"), "{shown}");

        std::mem::forget(keychain::unlock(&path, password.expose()).expect("unlocks"));
        assert_eq!(
            build(&folder.path().join("again")),
            "signed with the host's identity"
        );
        assert!(
            keychain::unlocked(&path).expect("status"),
            "an unlocked keychain stays unlocked"
        );
        drop(keychain::unlock(&path, password.expose()).expect("unlocks"));

        let bare = tempfile::tempdir().expect("home");
        let config = bare.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().expect("folder")).expect("folder");
        let text = serde_json::json!({"identity": identity.identity, "keychain": path});
        std::fs::write(config, text.to_string()).expect("config");
        let error = Signer::prepare(Some(bare.path()), &entitlements, &folder.path().join("scratch"))
            .expect_err("locked, no password")
            .to_string();
        assert!(
            error.contains("is locked and the config names no `keychain_password_file`"),
            "{error}"
        );
    }
}
