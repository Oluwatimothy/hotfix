use std::fmt;

/// Why a change cannot be made to a kernel that is running. It is an answer, not a failure: to refuse what cannot be
/// shown to be safe is what the forge is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It does not apply to this kernel's source, even with the changes before it that touch the same files.
    DoesNotApply(String),
    /// The source does not compile once changed.
    DoesNotCompile(String),
    /// None of it is compiled into this kernel, or what is compiles to the same code: there is nothing to fix.
    NotInThisKernel,
    /// It changes something that is not C: assembly, the configuration, or how the kernel is built.
    NotOnlyC(String),
    /// It changes what only runs as the kernel starts, which it already has.
    OnlyAtBoot(String),
    /// It changes what a type looks like in memory, and values of the old kind are in memory now.
    Layout(String),
    /// It changes data that the kernel already has and uses.
    Data(String),
    /// It changes code whose old version may not be replaced: the engine, or the kernel as it changes itself, uses it.
    Untouchable(String),
    /// The function is too short to hold a jump, or the kernel rewrites it where the jump would go.
    NoRoom(String),
    /// What the compiler made here is not what runs there, so nothing found out here would hold there.
    NotTheRunningCode(String),
    /// The code uses something in a way the forge does not know.
    Unknown(String),
}

impl Refusal {
    /// The kind of refusal, in a word or two, to count them by.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::DoesNotApply(_) => "does not apply",
            Self::DoesNotCompile(_) => "does not compile",
            Self::NotInThisKernel => "not in this kernel",
            Self::NotOnlyC(_) => "not only C",
            Self::OnlyAtBoot(_) => "only at boot",
            Self::Layout(_) => "changes a type",
            Self::Data(_) => "changes data",
            Self::Untouchable(_) => "untouchable",
            Self::NoRoom(_) => "no room",
            Self::NotTheRunningCode(_) => "not the running code",
            Self::Unknown(_) => "unknown",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DoesNotApply(what) => write!(f, "it does not apply to this kernel's source: {what}"),
            Self::DoesNotCompile(what) => write!(f, "the changed source does not compile: {what}"),
            Self::NotInThisKernel => f.write_str("none of it changes code that is in this kernel"),
            Self::NotOnlyC(what) => write!(f, "it changes {what}, and only C can be replaced in a running kernel"),
            Self::OnlyAtBoot(what) => write!(f, "{what} only runs as the kernel starts, which it already has"),
            Self::Layout(what) => write!(f, "{what}, and there are old ones in memory"),
            Self::Data(what) => write!(f, "{what}"),
            Self::Untouchable(what) => write!(f, "{what}"),
            Self::NoRoom(what) => write!(f, "{what}"),
            Self::NotTheRunningCode(what) => write!(f, "{what}: this is not what runs"),
            Self::Unknown(what) => write!(f, "{what}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// Ends the function with a refusal.
macro_rules! refuse {
    ($kind:ident) => {
        return Err(crate::Refusal::$kind.into())
    };
    ($kind:ident, $($what:tt)*) => {
        return Err(crate::Refusal::$kind(format!($($what)*)).into())
    };
}
pub(crate) use refuse;
