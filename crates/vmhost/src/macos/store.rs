//! The macOS store: installed macOS images, each verified once when it is installed, and the folders of the macOS
//! jobs that run.
//!
//! ```text
//! <store>/images/<version>/  disk.img, aux.img, hardware-model.bin, manifest.json, verified
//! <store>/jobs/<job>/        the job's clones of disk.img and aux.img, its share, who runs it
//! ```
//!
//! An image is the bundle a person made from Apple's IPSW: the three files and `manifest.json`, which names each
//! file's SHA-256 and size. `install` copies the bundle in (a clone on the store's own volume) and checks every byte
//! against the manifest on the way; only then is `verified` written and the folder named by its version. A job
//! trusts what is installed: hashing 50 GB at every start is too slow, so the store is the Runner's user's alone.

use crate::layout::private;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// The files a macOS image has beside its manifest, each named in it.
pub const IMAGE_FILES: [&str; 3] = [DISK, AUX, HARDWARE_MODEL];
/// The system disk.
pub const DISK: &str = "disk.img";
/// The auxiliary storage (the guest's NVRAM).
pub const AUX: &str = "aux.img";
/// The hardware model Virtualization.framework wrote when it installed the guest.
pub const HARDWARE_MODEL: &str = "hardware-model.bin";
/// The manifest.
pub const MANIFEST: &str = "manifest.json";
/// Written last by an install, once every file matched the manifest.
const VERIFIED: &str = "verified";
/// A manifest is small; one larger than this is no manifest.
const MANIFEST_MAX: u64 = 64 << 10;

/// What a macOS image is, as its `manifest.json` says. The settings name the manifest by its SHA-256, which makes it
/// and every file it names the owner's. Other fields are read past: the IPSW's hash an image builder writes is
/// nothing an install here can check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The image's version, the name it is installed under.
    pub version: String,
    /// The guest's macOS, such as `26.6.2`.
    pub macos_version: String,
    /// Its build, such as `25G83`.
    pub macos_build: String,
    /// The version of GitHub's Actions runner baked into it.
    pub runner_version: String,
    /// Every file of the image but the manifest, by name.
    pub files: BTreeMap<String, FileEntry>,
}

/// One file of an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// Its SHA-256, 64 lowercase hex digits.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

/// Whether a text is a SHA-256 as manifests and settings write one: 64 lowercase hex digits.
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_plain(text: &str, longest: usize) -> bool {
    !text.is_empty()
        && text.len() <= longest
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

impl Manifest {
    /// Reads a manifest and checks every field: exactly [`IMAGE_FILES`], hashes of 64 hex digits, versions that are
    /// plain names.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        let manifest: Manifest =
            serde_json::from_slice(bytes).map_err(|error| format!("{MANIFEST}: {error}"))?;
        if !cf_image::store::is_version(&manifest.version) {
            return Err(format!("{MANIFEST}: the version is not a plain name"));
        }
        parse_version(&manifest.macos_version).map_err(|why| format!("{MANIFEST}: macos_version {why}"))?;
        if !is_plain(&manifest.macos_build, 32) || !is_plain(&manifest.runner_version, 32) {
            return Err(format!(
                "{MANIFEST}: macos_build and runner_version are plain names"
            ));
        }
        let named: Vec<&str> = manifest.files.keys().map(String::as_str).collect();
        let mut wanted = IMAGE_FILES.to_vec();
        wanted.sort_unstable();
        if named != wanted {
            return Err(format!(
                "{MANIFEST}: the files are {named:?}, and an image has exactly {wanted:?}"
            ));
        }
        if let Some((name, _)) = manifest.files.iter().find(|(_, entry)| !is_sha256(&entry.sha256)) {
            return Err(format!(
                "{MANIFEST}: the sha256 of {name} is not 64 lowercase hex digits"
            ));
        }
        Ok(manifest)
    }
}

/// Refuses a manifest whose SHA-256 is not the one the settings name (`macos.image_sha256`).
fn named(bytes: &[u8], wanted: &str) -> Result<(), String> {
    let found = hex(&Sha256::digest(bytes));
    if found != wanted {
        return Err(format!(
            "this {MANIFEST} has the SHA-256 {found}, and the settings' macos.image_sha256 names {wanted}: the image \
             is not the one the settings name"
        ));
    }
    Ok(())
}

/// A macOS version as numbers: `26.6.2` is `[26, 6, 2]`, and a missing part is 0.
pub fn parse_version(text: &str) -> Result<[u32; 3], String> {
    let parts: Vec<&str> = text.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("{text:?} is not one to three numbers with dots"));
    }
    let mut version = [0; 3];
    for (slot, part) in version.iter_mut().zip(&parts) {
        if part.is_empty() || part.len() > 6 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("{text:?} is not one to three numbers with dots"));
        }
        *slot = part.parse().map_err(|_| format!("{text:?} is not a version"))?;
    }
    Ok(version)
}

/// Refuses an image whose macOS is newer than the host's: Virtualization.framework runs a guest no newer than its
/// host, and a refusal at the start of every job would be no better.
pub fn not_newer_than_host(image: &str, host: Option<&str>) -> Result<(), String> {
    let Some(host) = host else {
        return Err("macOS guests run only on a Mac, whose macOS version could not be read".into());
    };
    let (guest, mac) = (parse_version(image)?, parse_version(host)?);
    if guest > mac {
        return Err(format!(
            "the image's macOS {image} is newer than this Mac's {host}: update the Mac or install an older image"
        ));
    }
    Ok(())
}

/// This Mac's macOS version (`sysctl kern.osproductversion`); `None` elsewhere or when it cannot be read.
pub fn host_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut buffer = [0u8; 64];
        let mut length = buffer.len();
        // SAFETY: the name is NUL terminated, the buffer has `length` bytes of room, and the call writes no more.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return None;
        }
        let text = std::str::from_utf8(&buffer[..length.min(buffer.len())]).ok()?;
        let text = text.trim_end_matches('\0').trim();
        parse_version(text).ok().map(|_| text.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// The macOS store in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacStore(PathBuf);

/// What an install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    /// The image is in the store now, verified.
    New(Manifest),
    /// It was there already, verified; nothing was copied.
    Already(Manifest),
}

impl MacStore {
    /// The store in this folder, which need not exist yet.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self(root.as_ref().to_path_buf())
    }

    /// The store's folder.
    pub fn root(&self) -> &Path {
        &self.0
    }

    /// `images/`.
    pub fn images(&self) -> PathBuf {
        self.0.join("images")
    }

    /// An installed image's folder.
    pub fn image(&self, version: &str) -> PathBuf {
        self.images().join(version)
    }

    /// `jobs/`: one folder a running macOS job.
    pub fn jobs(&self) -> PathBuf {
        self.0.join("jobs")
    }

    /// A job's folder.
    pub fn job(&self, job: &str) -> PathBuf {
        self.jobs().join(job)
    }

    /// The installed, verified image of this version, checked cheaply: its manifest, the mark an install writes last,
    /// and each file there with its size. The bytes were checked when it was installed.
    pub fn installed(&self, version: &str) -> Result<Manifest, String> {
        if !cf_image::store::is_version(version) {
            return Err(format!("{version:?} is not a version an image may have"));
        }
        let folder = self.image(version);
        if !folder.join(VERIFIED).is_file() {
            return Err(format!(
                "the macOS image {version} is not installed (codefusion-runner macos-image install)"
            ));
        }
        let manifest = Manifest::parse(&read_small(&folder.join(MANIFEST))?)?;
        if manifest.version != version {
            return Err(format!(
                "the macOS image in {version} says it is {}",
                manifest.version
            ));
        }
        for (name, entry) in &manifest.files {
            let path = folder.join(name);
            let found =
                fs::symlink_metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            if !found.is_file() || found.len() != entry.size {
                return Err(format!(
                    "{} is not the file the image was installed with",
                    path.display()
                ));
            }
        }
        for trusted in [&folder, &self.images(), &self.0] {
            private(trusted)?;
        }
        Ok(manifest)
    }

    /// [`MacStore::installed`], and its manifest the one the settings name by its SHA-256.
    pub fn installed_as(&self, version: &str, manifest_sha256: &str) -> Result<Manifest, String> {
        let manifest = self.installed(version)?;
        named(&read_small(&self.image(version).join(MANIFEST))?, manifest_sha256)?;
        Ok(manifest)
    }

    /// Installs the bundle in `bundle` as `version`, its manifest the one whose SHA-256 is `manifest_sha256`: refuses a bundle with a file the manifest does not name, one
    /// it names missing, anything that is not a plain file (a link, a folder), a version other than its manifest's
    /// and an image newer than `host`'s macOS. Each file is cloned into the store when it is on the same volume and
    /// copied otherwise, its bytes hashed in the store, so what is checked is what stays. One install at a time.
    pub fn install(
        &self,
        bundle: &Path,
        version: &str,
        manifest_sha256: &str,
        host: Option<&str>,
    ) -> Result<Installed, String> {
        if !cf_image::store::is_version(version) {
            return Err(format!("{version:?} is not a version an image may have"));
        }
        let manifest_bytes = read_small(&bundle.join(MANIFEST))?;
        named(&manifest_bytes, manifest_sha256)?;
        let manifest = Manifest::parse(&manifest_bytes)?;
        if manifest.version != version {
            return Err(format!(
                "the bundle is version {} and was to be installed as {version}",
                manifest.version
            ));
        }
        not_newer_than_host(&manifest.macos_version, host)?;
        let mut seen = Vec::new();
        for entry in fs::read_dir(bundle).map_err(|error| format!("{}: {error}", bundle.display()))? {
            let entry = entry.map_err(|error| format!("{}: {error}", bundle.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().map_err(|error| format!("{name}: {error}"))?;
            if kind.is_symlink() {
                return Err(format!(
                    "{name} is a symbolic link: a bundle has plain files only"
                ));
            }
            if name != MANIFEST && !manifest.files.contains_key(&name) {
                return Err(format!(
                    "{name} is not in the manifest: a bundle has nothing else"
                ));
            }
            if !kind.is_file() {
                return Err(format!("{name} is not a plain file"));
            }
            seen.push(name);
        }
        if let Some(missing) = manifest.files.keys().find(|name| !seen.contains(name)) {
            return Err(format!("{missing} is missing from the bundle"));
        }

        make_private_dir(&self.0)?;
        private(&self.0)?;
        let images = self.images();
        make_private_dir(&images)?;
        let lock = fs::File::open(&images).map_err(|error| format!("{}: {error}", images.display()))?;
        if lock.try_lock().is_err() {
            return Err("another macOS image install runs; one at a time".into());
        }
        if let Ok(there) = self.installed(version) {
            return if there == manifest {
                Ok(Installed::Already(there))
            } else {
                Err(format!("another image is installed as {version}"))
            };
        }
        let target = self.image(version);
        if target.exists() {
            // What an install left half done, or another image under this name that never verified.
            fs::remove_dir_all(&target).map_err(|error| format!("{}: {error}", target.display()))?;
        }
        let staging = images.join(format!(".{version}.partial"));
        let _ = fs::remove_dir_all(&staging);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|error| format!("{}: {error}", staging.display()))?;
        let done = (|| {
            for (name, entry) in &manifest.files {
                take_file(&bundle.join(name), &staging.join(name), entry)
                    .map_err(|why| format!("{name}: {why}"))?;
            }
            crate::layout::write_private(&staging.join(MANIFEST), &manifest_bytes)
                .map_err(|error| format!("{MANIFEST}: {error}"))?;
            crate::layout::write_private(&staging.join(VERIFIED), b"verified at install\n")
                .map_err(|error| format!("{VERIFIED}: {error}"))?;
            fs::rename(&staging, &target).map_err(|error| format!("{}: {error}", target.display()))
        })();
        if let Err(why) = done {
            let _ = fs::remove_dir_all(&staging);
            return Err(why);
        }
        drop(lock);
        Ok(Installed::New(manifest))
    }
}

fn make_private_dir(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// A small file that is a plain file and not a link.
fn read_small(path: &Path) -> Result<Vec<u8>, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let found = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !found.is_file() || found.len() > MANIFEST_MAX {
        return Err(format!(
            "{} is not a plain file of at most 64 KiB",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(MANIFEST_MAX)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(bytes)
}

/// Puts one file of the bundle into the store and checks the store's copy against its entry: a clone when both are
/// on one volume, else a copy that hashes as it writes.
fn take_file(from: &Path, to: &Path, entry: &FileEntry) -> Result<(), String> {
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(from)
        .map_err(|error| error.to_string())?;
    let found = source.metadata().map_err(|error| error.to_string())?;
    if !found.is_file() {
        return Err("not a plain file".into());
    }
    if found.len() != entry.size {
        return Err(format!(
            "{} bytes where the manifest says {}",
            found.len(),
            entry.size
        ));
    }
    let same_volume = to
        .parent()
        .and_then(|folder| fs::metadata(folder).ok())
        .is_some_and(|folder| folder.dev() == found.dev());
    let digest = if same_volume && clone(from, to) {
        let copy = fs::File::open(to).map_err(|error| error.to_string())?;
        hash(copy, None)?
    } else {
        let out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(to)
            .map_err(|error| error.to_string())?;
        hash(source, Some(out))?
    };
    let size = fs::metadata(to).map_err(|error| error.to_string())?.len();
    if size != entry.size {
        return Err(format!("{size} bytes where the manifest says {}", entry.size));
    }
    if digest != entry.sha256 {
        return Err(format!(
            "SHA-256 {digest} where the manifest says {}",
            entry.sha256
        ));
    }
    fs::set_permissions(to, fs::Permissions::from_mode(0o600)).map_err(|error| error.to_string())
}

/// What a file takes of its disk that no other file shares: for an APFS clone, the blocks written since it was
/// cloned. `None` when the file is not there.
pub fn owned_bytes(path: &Path) -> Option<u64> {
    let found = fs::symlink_metadata(path).ok()?;
    #[cfg(target_os = "macos")]
    if let Some(private) = private_size(path) {
        return Some(private);
    }
    // No private size from the file system (not APFS, or not macOS): the allocated blocks, which for a clone count
    // the blocks it still shares with its image too, so a clone counts as more than it took.
    Some(found.blocks().saturating_mul(512))
}

/// APFS's private size of a file: the bytes of its blocks no clone shares (`ATTR_CMNEXT_PRIVATESIZE`). `None` when
/// the file system does not say.
#[cfg(target_os = "macos")]
fn private_size(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_PRIVATESIZE,
    };
    // The answer: its length, the attributes returned (five groups), then the size as an off_t.
    let mut answer = [0u8; 4 + 20 + 8 + 8];
    // SAFETY: a NUL terminated path, the list of what is asked, and a buffer of the length passed, which the call
    // writes at most that much of. FSOPT_NOFOLLOW reads a link itself, which is never a clone of an image.
    let read = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut wanted).cast(),
            answer.as_mut_ptr().cast(),
            answer.len(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    let word = |at: usize| {
        answer
            .get(at..at + 4)
            .and_then(|bytes| Some(u32::from_ne_bytes(bytes.try_into().ok()?)))
    };
    let length = usize::try_from(word(0)?).ok()?;
    // The fork group of the attributes returned, after the common, volume, directory and file groups.
    if read != 0 || length < 32 || word(4 + 16)? & libc::ATTR_CMNEXT_PRIVATESIZE == 0 {
        return None;
    }
    let size = i64::from_ne_bytes(answer.get(24..32)?.try_into().ok()?);
    u64::try_from(size).ok()
}

/// An APFS clone of `from` at `to`; false when the file system makes none.
fn clone(from: &Path, to: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        /// `<sys/clonefile.h>`: a link in place of the source is not followed.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        if let (Ok(from), Ok(to)) = (
            CString::new(from.as_os_str().as_bytes()),
            CString::new(to.as_os_str().as_bytes()),
        ) {
            // SAFETY: clonefile reads two NUL terminated paths; CLONE_NOFOLLOW refuses a link in place of the source.
            return unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } == 0;
        }
    }
    let _ = (from, to);
    false
}

/// Bytes in lowercase hex.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The SHA-256 of what `from` holds, in hex, written on to `out` when there is one.
fn hash(mut from: fs::File, mut out: Option<fs::File>) -> Result<String, String> {
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 4 << 20];
    loop {
        let read = from.read(&mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        if let Some(out) = &mut out {
            out.write_all(&buffer[..read])
                .map_err(|error| error.to_string())?;
        }
    }
    if let Some(out) = out {
        out.sync_all().map_err(|error| error.to_string())?;
    }
    Ok(hex(&digest.finalize()))
}
