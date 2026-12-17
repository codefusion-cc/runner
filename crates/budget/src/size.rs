use crate::GIB;

/// The size of a job's VM, named by its `runs-on` label.
///
/// A deploy size ([`Size::is_deploy`]) is the deploy twin of a machine size: the same machine, memory, vCPUs and
/// image, asked for by a label of its own so that deploys get scale sets of their own. Its jobs take the first turn,
/// its sets are offered first, and only its jobs may book the room the owner keeps for deploys
/// ([`crate::Settings::deploy_reserve`]). A twin is a variant here and an arm of [`Size::machine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Size {
    /// `cf-2g`
    G2,
    /// `cf-4g`, and what `self-hosted` means
    G4,
    /// `cf-6g`
    G6,
    /// `cf-8g`
    G8,
    /// `cf-deploy`: a deploy in a `cf-2g` machine
    Deploy2,
    /// `cf-deploy-4g`: a deploy in a `cf-4g` machine
    Deploy4,
}

impl Size {
    /// Every machine size, smallest first: the machines there are. Deploy sizes are twins of these.
    pub const ALL: [Size; 4] = [Size::G2, Size::G4, Size::G6, Size::G8];

    /// The deploy sizes, smallest first.
    pub const DEPLOY: [Size; 2] = [Size::Deploy2, Size::Deploy4];

    /// Every size a scale set may ask for: the machine sizes, then the deploy sizes. Per-size tables are indexed by
    /// [`Size::index`] in this order.
    pub const EVERY: [Size; 6] = [
        Size::G2,
        Size::G4,
        Size::G6,
        Size::G8,
        Size::Deploy2,
        Size::Deploy4,
    ];

    /// The label of workflows that carried no size before sizes existed. It means [`Size::G4`].
    pub const UNSIZED_LABEL: &'static str = "self-hosted";

    /// The machine size this one runs in: itself, or the size a deploy size is the twin of.
    pub const fn machine(self) -> Size {
        match self {
            Size::Deploy2 => Size::G2,
            Size::Deploy4 => Size::G4,
            machine => machine,
        }
    }

    /// Whether this is a deploy size.
    pub const fn is_deploy(self) -> bool {
        matches!(self, Size::Deploy2 | Size::Deploy4)
    }

    /// The memory the VM is created with. It never grows or shrinks.
    pub const fn vm_bytes(self) -> u64 {
        match self {
            Size::G2 | Size::Deploy2 => 2 * GIB,
            Size::G4 | Size::Deploy4 => 4 * GIB,
            Size::G6 => 6 * GIB,
            Size::G8 => 8 * GIB,
        }
    }

    /// The label that asks for this size.
    pub const fn label(self) -> &'static str {
        match self {
            Size::G2 => "cf-2g",
            Size::G4 => "cf-4g",
            Size::G6 => "cf-6g",
            Size::G8 => "cf-8g",
            Size::Deploy2 => "cf-deploy",
            Size::Deploy4 => "cf-deploy-4g",
        }
    }

    /// Where this size sits in [`Size::EVERY`]; a machine size's is also its place in [`Size::ALL`].
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The size one label asks for; `None` for a label that names no size. GitHub compares labels without case.
    pub fn from_label(label: &str) -> Option<Size> {
        if label.eq_ignore_ascii_case(Self::UNSIZED_LABEL) {
            return Some(Size::G4);
        }
        Size::EVERY
            .into_iter()
            .find(|size| label.eq_ignore_ascii_case(size.label()))
    }

    /// The size a job's labels ask for. A size label wins over `self-hosted` next to it; `None` when no label
    /// names a size, or two labels name different ones (GitHub offers such a job to no scale set of ours).
    pub fn of_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Option<Size> {
        let mut named = None;
        let mut unsized_seen = false;
        for label in labels {
            if label.eq_ignore_ascii_case(Self::UNSIZED_LABEL) {
                unsized_seen = true;
            } else if let Some(size) = Size::from_label(label) {
                if named.is_some_and(|other| other != size) {
                    return None;
                }
                named = Some(size);
            }
        }
        named.or(unsized_seen.then_some(Size::G4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deploy_size_is_its_twins_machine_under_a_label_of_its_own() {
        assert_eq!(Size::Deploy2.machine(), Size::G2);
        assert_eq!(Size::Deploy4.machine(), Size::G4);
        assert_eq!(Size::Deploy2.vm_bytes(), Size::G2.vm_bytes());
        assert_eq!(Size::Deploy4.vm_bytes(), Size::G4.vm_bytes());
        assert!(Size::DEPLOY.iter().all(|size| size.is_deploy()));
        assert!(
            Size::ALL
                .iter()
                .all(|size| !size.is_deploy() && size.machine() == *size)
        );
        for (at, size) in Size::EVERY.into_iter().enumerate() {
            assert_eq!(size.index(), at);
            assert_eq!(Size::from_label(&size.label().to_uppercase()), Some(size));
        }
        assert_eq!(Size::of_labels(["cf-deploy", "self-hosted"]), Some(Size::Deploy2));
        assert_eq!(Size::of_labels(["cf-deploy", "cf-2g"]), None, "two sizes");
        assert_eq!(Size::of_labels(["cf-deploy", "cf-deploy-4g"]), None, "two sizes");
        assert_eq!(Size::from_label("cf-deploy-2g"), None);
    }
}
