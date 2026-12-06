//! Core dumps off: a dump of a process that holds secrets, and the record of them in [`crate::held`], would put them
//! on disk.

/// Sets this process's core file size limit, soft and hard, to zero, so that neither it nor a process it starts
/// leaves a core dump, and none of them can raise it again.
pub fn no_core_dumps() -> std::io::Result<()> {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: setrlimit reads the structure we own.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_limit() -> (libc::rlim_t, libc::rlim_t) {
        let mut limit = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: getrlimit writes the structure we own.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) }, 0);
        (limit.rlim_cur, limit.rlim_max)
    }

    #[test]
    fn after_it_no_core_dump_is_allowed_and_none_can_be_allowed_again() {
        no_core_dumps().expect("lowered");
        assert_eq!(core_limit(), (0, 0));
        let again = libc::rlimit {
            rlim_cur: 1 << 20,
            rlim_max: 1 << 20,
        };
        // Root may raise a hard limit; any other user may not.
        // SAFETY: geteuid takes nothing; setrlimit reads the structure we own.
        if unsafe { libc::geteuid() } != 0 {
            assert_ne!(
                unsafe { libc::setrlimit(libc::RLIMIT_CORE, &again) },
                0,
                "raised again"
            );
        }
        assert_eq!(core_limit(), (0, 0));
    }
}
