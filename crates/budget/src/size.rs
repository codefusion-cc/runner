use crate::GIB;

/// What the jobs of a size are for ([`Size::kind`]), from those that go last to those that go first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A machine size: any job.
    Ordinary,
    /// A merge size: jobs that hold up merges, such as a merge line's batch.
    Merge,
    /// A deploy size.
    Deploy,
}

/// The size of a job's VM, named by its `runs-on` label.
///
/// A deploy or a merge size ([`Size::kind`]) is the twin of a machine size: the same machine, memory, vCPUs and
/// image, asked for by a label of its own so that its jobs get scale sets of their own. GitHub hands a scale set its
/// oldest job, so only a label of its own lets a job pass older ones there. Its jobs go before ordinary ones, and its
/// sets are offered first. Only a deploy may book the room the owner keeps for deploys
/// ([`crate::Settings::deploy_reserve`]). A twin is a variant here and an arm of [`Size::machine`] and
/// [`Size::kind`].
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
    /// `cf-merge-2g`: a job that holds up merges in a `cf-2g` machine
    Merge2,
    /// `cf-merge-4g`: the same in a `cf-4g` machine
    Merge4,
    /// `cf-merge-6g`: the same in a `cf-6g` machine
    Merge6,
}

impl Size {
    /// Every machine size, smallest first: the machines there are. The other sizes are twins of these.
    pub const ALL: [Size; 4] = [Size::G2, Size::G4, Size::G6, Size::G8];

    /// The deploy sizes, smallest first.
    pub const DEPLOY: [Size; 2] = [Size::Deploy2, Size::Deploy4];

    /// The merge sizes, smallest first.
    pub const MERGE: [Size; 3] = [Size::Merge2, Size::Merge4, Size::Merge6];

    /// Every size a scale set may ask for: the machine sizes, then their twins. Per-size tables are indexed by
    /// [`Size::index`] in this order.
    pub const EVERY: [Size; 9] = [
        Size::G2,
        Size::G4,
        Size::G6,
        Size::G8,
        Size::Deploy2,
        Size::Deploy4,
        Size::Merge2,
        Size::Merge4,
        Size::Merge6,
    ];

    /// The label of workflows that carried no size before sizes existed. It means [`Size::G4`].
    pub const UNSIZED_LABEL: &'static str = "self-hosted";

    /// The machine size this one runs in: itself, or the size it is the twin of.
    pub const fn machine(self) -> Size {
        match self {
            Size::Deploy2 | Size::Merge2 => Size::G2,
            Size::Deploy4 | Size::Merge4 => Size::G4,
            Size::Merge6 => Size::G6,
            machine => machine,
        }
    }

    /// What its jobs are for.
    pub const fn kind(self) -> Kind {
        match self {
            Size::G2 | Size::G4 | Size::G6 | Size::G8 => Kind::Ordinary,
            Size::Merge2 | Size::Merge4 | Size::Merge6 => Kind::Merge,
            Size::Deploy2 | Size::Deploy4 => Kind::Deploy,
        }
    }

    /// Whether its jobs go before ordinary ones: a deploy or a merge size.
    pub const fn goes_ahead(self) -> bool {
        !matches!(self.kind(), Kind::Ordinary)
    }

    /// Whether this is a merge size.
    pub const fn is_merge(self) -> bool {
        matches!(self.kind(), Kind::Merge)
    }

    /// The size a machine that started is recorded and reported as. A merge size decides only when its job starts:
    /// from then on it is its twin, which a Runner and a console from before merge sizes know too.
    pub const fn started(self) -> Size {
        if self.is_merge() { self.machine() } else { self }
    }

    /// Whether this is a deploy size.
    pub const fn is_deploy(self) -> bool {
        matches!(self.kind(), Kind::Deploy)
    }

    /// The memory the VM is created with. It never grows or shrinks.
    pub const fn vm_bytes(self) -> u64 {
        match self {
            Size::G2 | Size::Deploy2 | Size::Merge2 => 2 * GIB,
            Size::G4 | Size::Deploy4 | Size::Merge4 => 4 * GIB,
            Size::G6 | Size::Merge6 => 6 * GIB,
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
            Size::Merge2 => "cf-merge-2g",
            Size::Merge4 => "cf-merge-4g",
            Size::Merge6 => "cf-merge-6g",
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

    #[test]
    fn a_merge_size_is_its_twins_machine_and_no_deploy() {
        let twins = [
            (Size::Merge2, Size::G2, "cf-merge-2g"),
            (Size::Merge4, Size::G4, "cf-merge-4g"),
            (Size::Merge6, Size::G6, "cf-merge-6g"),
        ];
        assert_eq!(Size::MERGE, twins.map(|(size, ..)| size));
        for (size, machine, label) in twins {
            assert_eq!(
                (size.machine(), size.started(), size.vm_bytes()),
                (machine, machine, machine.vm_bytes())
            );
            assert_eq!(size.kind(), Kind::Merge);
            assert!(size.goes_ahead() && !size.is_deploy());
            assert_eq!(size.label(), label);
            assert_eq!(Size::of_labels([label, "self-hosted"]), Some(size));
            assert_eq!(Size::of_labels([label, machine.label()]), None, "two sizes");
            assert_eq!(Size::of_labels([label, "cf-deploy-4g"]), None, "two sizes");
        }
        assert!(Size::DEPLOY.iter().all(|size| size.started() == *size));
        for none in ["cf-merge", "cf-merge-8g", "cf-merge-04g"] {
            assert_eq!(Size::from_label(none), None, "{none}");
        }
    }
}
