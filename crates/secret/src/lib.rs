//! A value that never shows itself.
//!
//! [`Secret`] holds a token, a key or a configuration that must not reach a log, an error message or a debug dump.
//! `Debug` prints `Secret(..)` and nothing of the value; there is no `Display`, no `Serialize`, and no `Clone` for
//! types that do not already allow it. The value comes out only through [`Secret::expose`], so every use of it can be
//! found with a search.
//!
//! Every value wrapped is also written down in [`held`], for the filter that removes them from text that leaves the
//! host: a new kind of secret is collected the moment it is wrapped. A value is zeroed when its last [`Secret`] goes,
//! and the record's copy when it leaves the record.

mod dumps;
mod file;
mod held;
#[cfg(any(test, feature = "watch"))]
pub mod watch;

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

pub use dumps::no_core_dumps;
pub use file::{private_dir, read_private, replace_private, replace_private_as};
pub use held::{HISTORY, HISTORY_BYTES, HISTORY_FOR, Remember, forget_held, held, keep_time_by};
use zeroize::Zeroize;

/// A value that must not be printed. See the [crate documentation](crate).
#[derive(Clone)]
pub struct Secret<T: Remember> {
    value: T,
    /// Keeps the value in [`held`] while this or a clone of it lives.
    _held: Option<Arc<held::Mark>>,
}

impl<T: Remember> Drop for Secret<T> {
    fn drop(&mut self) {
        self.value.wipe();
    }
}

/// A copy of a secret's bytes that is zeroed when it is dropped, and shows nothing of itself: no `Debug`, `Display`
/// or `Serialize`. Built with the room it needs: a buffer that grows leaves its old bytes behind.
pub struct Wiped<T: Zeroize>(T);

impl<T: Zeroize> Wiped<T> {
    /// Takes `value`, to zero it when it is dropped.
    pub fn new(value: T) -> Wiped<T> {
        Wiped(value)
    }
}

impl<T: Zeroize> Deref for Wiped<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Zeroize> DerefMut for Wiped<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Zeroize> Drop for Wiped<T> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl<T: Remember> Secret<T> {
    /// Wraps a value, and writes it down in [`held`].
    pub fn new(value: T) -> Self {
        let _held = held::remember(value.bytes());
        Secret { value, _held }
    }

    /// Wraps a value that must not be printed but is not written down in [`held`], so the filter leaves it in
    /// text: one the host's own lines name anyway, such as an address, whose pieces would cut every line like it.
    pub fn unheld(value: T) -> Self {
        Secret { value, _held: None }
    }
}

impl<T: Remember> Secret<T> {
    /// The value. Whoever calls this is responsible for where it goes: not into a log line, an error or a file.
    pub fn expose(&self) -> &T {
        &self.value
    }
}

impl<T: Remember + PartialEq> PartialEq for Secret<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Remember + Eq> Eq for Secret<T> {}

impl<T: Remember> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl<T: Remember> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Secret::new(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_nothing_of_the_value() {
        let _serial = held::tests::serial();
        let secret = Secret::new("ghs_supersecret".to_string());
        assert_eq!(format!("{secret:?}"), "Secret(..)");
        assert_eq!(format!("{secret:#?}"), "Secret(..)");
    }

    #[test]
    fn a_struct_holding_a_secret_does_not_show_it() {
        let _serial = held::tests::serial();
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder {
            name: &'static str,
            token: Secret<String>,
        }
        let shown = format!(
            "{:?}",
            Holder {
                name: "mac-a",
                token: Secret::new("ghs_abc123".into())
            }
        );
        assert_eq!(shown, r#"Holder { name: "mac-a", token: Secret(..) }"#);
    }

    #[test]
    fn expose_gives_the_value_back() {
        let _serial = held::tests::serial();
        let secret = Secret::new(vec![1u8, 2, 3]);
        assert_eq!(secret.expose(), &[1, 2, 3]);
    }
}
