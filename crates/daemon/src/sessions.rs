//! The message sessions this Runner holds open at GitHub, one file each in `<state>/sessions/<scale set>.json`, so
//! that the Runner that starts next on this state folder ends a session its predecessor left open (it died, its
//! machine lost power, its stop ran out of time) instead of waiting for GitHub to drop it, which takes some 25
//! minutes in which the scale set gets no job.
//!
//! A file is written as soon as a session opens and removed once GitHub ended it, or said it had it no more. It
//! holds what the console's `scaleset/session/close` takes and nothing more: the repository, the scale set's number
//! and the session's. No token is kept: the close goes through the console with the machine's own token, which the
//! console scopes to the machine's own scale sets. Files are written whole (a temporary file, then a rename), in a
//! folder only the Runner's user can open. Only the process that holds the state folder's lock
//! (`<state>/runner.lock`) runs a service, so only it reads or ends a recorded session.
//!
//! A file that cannot be read (cut short, empty, not JSON, of a newer shape) is passed over with a line in the log,
//! left as it is until the next session's record replaces it, and never keeps the Runner from starting: the session
//! it may have named expires by itself, as before.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The shape of the records this Runner writes. A record of another shape is read as none.
const SHAPE: u32 = 1;

/// The largest record read: a record is some 200 bytes, and a file far larger is not one.
const MAX_BYTES: u64 = 4096;

/// The folder of the session records in a state folder.
pub fn sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("sessions")
}

/// A session this Runner opened and has not seen ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRecord {
    /// [`SHAPE`].
    pub shape: u32,
    /// `owner/name`.
    pub repo: String,
    /// GitHub's number of the scale set.
    pub scale_set_id: i64,
    /// GitHub's id of the session.
    pub session_id: String,
}

impl SessionRecord {
    /// The record of a session of the scale set `scale_set_id` of `repo`.
    pub fn new(repo: &str, scale_set_id: i64, session_id: &str) -> SessionRecord {
        SessionRecord {
            shape: SHAPE,
            repo: repo.to_string(),
            scale_set_id,
            session_id: session_id.to_string(),
        }
    }
}

/// What a scale set's record says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// No session of the scale set is recorded.
    Nothing,
    /// This one is.
    Session(SessionRecord),
    /// The file is there and is no record this Runner can use, for this reason.
    Unusable(String),
}

/// The session records of one state folder. With no folder, nothing is kept and nothing is found.
#[derive(Debug, Clone, Default)]
pub struct SessionBook {
    dir: Option<PathBuf>,
}

impl SessionBook {
    /// Records kept in `dir`, made (mode 0700) at the first write.
    pub fn in_dir(dir: PathBuf) -> SessionBook {
        SessionBook { dir: Some(dir) }
    }

    /// A book that keeps nothing.
    pub fn none() -> SessionBook {
        SessionBook { dir: None }
    }

    /// The file of the scale set `name`; none for a name that is no plain file name (a scale set's is lowercase
    /// letters, digits and dashes) or a book that keeps nothing.
    fn path(&self, name: &str) -> Option<PathBuf> {
        let plain = !name.is_empty()
            && name.len() <= cf_console_client::SET_NAME_MAX
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        let dir = self.dir.as_ref()?;
        plain.then(|| dir.join(format!("{name}.json")))
    }

    /// Records the session of the scale set `name`, replacing what was recorded of it.
    pub fn write(&self, name: &str, record: &SessionRecord) -> std::io::Result<()> {
        let Some(path) = self.path(name) else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            cf_secret::private_dir(dir)?;
        }
        let mut bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        cf_secret::replace_private(&path, &bytes)
    }

    /// What is recorded of the scale set `name`.
    pub fn read(&self, name: &str) -> Recorded {
        use std::io::Read as _;
        let Some(path) = self.path(name) else {
            return Recorded::Nothing;
        };
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Recorded::Nothing,
            Err(error) => return Recorded::Unusable(format!("{}: {error}", path.display())),
        };
        let mut bytes = Vec::new();
        if let Err(error) = file.take(MAX_BYTES + 1).read_to_end(&mut bytes) {
            return Recorded::Unusable(format!("{}: {error}", path.display()));
        }
        if bytes.len() as u64 > MAX_BYTES {
            return Recorded::Unusable(format!("{}: larger than a record", path.display()));
        }
        match serde_json::from_slice::<SessionRecord>(&bytes) {
            Ok(record) if record.shape != SHAPE => Recorded::Unusable(format!(
                "{}: a record of shape {}, not {SHAPE}",
                path.display(),
                record.shape
            )),
            Ok(record)
                if !cf_console_client::is_session_id(&record.session_id) || record.scale_set_id <= 0 =>
            {
                Recorded::Unusable(format!("{}: names no session", path.display()))
            }
            Ok(record) => Recorded::Session(record),
            Err(error) => Recorded::Unusable(format!("{}: {error}", path.display())),
        }
    }

    /// Forgets the scale set `name`'s record of the session `session_id`, and only of that one: a record a newer
    /// session of the same scale set wrote since stays. One that is not there is forgotten already.
    pub fn remove_session(&self, name: &str, session_id: &str) -> std::io::Result<()> {
        match self.read(name) {
            Recorded::Session(record) if record.session_id != session_id => Ok(()),
            _ => self.remove(name),
        }
    }

    /// Forgets the scale set `name`'s record. One that is not there is forgotten already.
    pub fn remove(&self, name: &str) -> std::io::Result<()> {
        let Some(path) = self.path(name) else {
            return Ok(());
        };
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const SET: &str = "gcp-ci-1--app-4g-1a2b3c";

    fn book() -> (tempfile::TempDir, SessionBook) {
        let dir = tempfile::tempdir().expect("dir");
        let book = SessionBook::in_dir(sessions_dir(dir.path()));
        (dir, book)
    }

    #[test]
    fn a_record_is_read_back_as_written_and_is_the_runners_alone() {
        let (dir, book) = book();
        assert_eq!(book.read(SET), Recorded::Nothing);
        let record = SessionRecord::new("acme/app", 10, "5e550001-0000-4000-8000-000000000001");
        book.write(SET, &record).expect("written");
        assert_eq!(book.read(SET), Recorded::Session(record));
        let folder = sessions_dir(dir.path());
        let mode = |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&folder.join(format!("{SET}.json"))), 0o600);
        let text = std::fs::read_to_string(folder.join(format!("{SET}.json"))).expect("text");
        assert_eq!(
            text,
            "{\"shape\":1,\"repo\":\"acme/app\",\"scaleSetId\":10,\"sessionId\":\"5e550001-0000-4000-8000-000000000001\"}\n",
            "the repository and two numbers: nothing a stranger could use"
        );
        book.remove(SET).expect("removed");
        assert_eq!(book.read(SET), Recorded::Nothing);
        book.remove(SET)
            .expect("a record that is gone is forgotten already");
    }

    #[test]
    fn a_file_that_is_no_record_is_unusable_and_never_a_session() {
        let (dir, book) = book();
        let folder = sessions_dir(dir.path());
        std::fs::create_dir_all(&folder).expect("folder");
        let written = r#"{"shape":1,"repo":"acme/app","scaleSetId":10,"sessionId":"abc"}"#;
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", vec![]),
            ("cut short", written.as_bytes()[..30].to_vec()),
            ("not JSON", b"\x00\xffnot json".to_vec()),
            (
                "a newer shape",
                br#"{"shape":2,"repo":"acme/app","scaleSetId":10,"sessionId":"abc"}"#.to_vec(),
            ),
            (
                "a newer shape with more fields",
                br#"{"shape":2,"repo":"acme/app","scaleSetId":10,"sessionId":"abc","owner":"x"}"#.to_vec(),
            ),
            (
                "no session",
                br#"{"shape":1,"repo":"acme/app","scaleSetId":10,"sessionId":""}"#.to_vec(),
            ),
            (
                "a session id the console refuses",
                br#"{"shape":1,"repo":"acme/app","scaleSetId":10,"sessionId":"../x"}"#.to_vec(),
            ),
            (
                "no scale set",
                br#"{"shape":1,"repo":"acme/app","scaleSetId":0,"sessionId":"abc"}"#.to_vec(),
            ),
            ("far too large", vec![b' '; 1 << 20]),
        ];
        for (what, bytes) in cases {
            std::fs::write(folder.join(format!("{SET}.json")), &bytes).expect("write");
            assert!(
                matches!(book.read(SET), Recorded::Unusable(_)),
                "{what}: {:?}",
                book.read(SET)
            );
        }
        std::fs::write(folder.join(format!("{SET}.json")), written).expect("write");
        assert!(
            matches!(book.read(SET), Recorded::Session(_)),
            "the same file, whole"
        );
    }

    #[test]
    fn a_name_that_is_no_plain_file_name_is_neither_kept_nor_read() {
        let (dir, book) = book();
        let record = SessionRecord::new("acme/app", 10, "abc");
        for name in ["", "../escape", "a/b", ".hidden", "-x", "UPPER", &"a".repeat(101)] {
            book.write(name, &record).expect("nothing written");
            assert_eq!(book.read(name), Recorded::Nothing, "{name:?}");
        }
        assert!(!sessions_dir(dir.path()).exists(), "nothing was written anywhere");
    }

    #[test]
    fn the_end_of_an_older_session_leaves_the_record_of_a_newer_one() {
        let (_dir, book) = book();
        let older = "5e550001-0000-4000-8000-000000000001";
        let newer = SessionRecord::new("acme/app", 10, "5e550001-0000-4000-8000-000000000002");
        book.write(SET, &newer).expect("written");
        book.remove_session(SET, older).expect("nothing removed");
        assert_eq!(
            book.read(SET),
            Recorded::Session(newer.clone()),
            "the newer session stays recorded"
        );
        book.remove_session(SET, &newer.session_id).expect("removed");
        assert_eq!(book.read(SET), Recorded::Nothing);
        book.remove_session(SET, older)
            .expect("a record that is gone is forgotten already");
    }

    #[test]
    fn a_book_that_keeps_nothing_finds_nothing() {
        let book = SessionBook::none();
        book.write(SET, &SessionRecord::new("acme/app", 10, "abc"))
            .expect("kept nowhere");
        assert_eq!(book.read(SET), Recorded::Nothing);
    }
}
