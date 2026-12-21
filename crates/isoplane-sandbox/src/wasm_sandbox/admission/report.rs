use isoplane_contracts::guest::exports;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViolationCode {
    /// The artifact belongs to a different local-debug execution mode.
    LocalDebugArtifact,
    /// The initializer cannot yield a reproducible template.
    NonReplayable,
    /// **V1** — component types fail to match the declared world, or any
    /// import lies outside the world's allowlist.
    V1UndeclaredImport,
    /// **V1** — a required guest export is missing, or a mutable global is
    /// not exported, which leaves it outside what the host restores.
    V1MissingExport,
    /// **V1** — a declared import, or a required export, has the wrong
    /// signature. Name-only matching would be theatre: the world is a set of
    /// *types*, and half a type check is not a type check.
    V1SignatureMismatch,
    /// **V2** — the binary requires disabled engine features: threads, shared
    /// memory, atomics, relaxed SIMD, exceptions beyond the profile.
    /// `memory.atomic.wait*`/`notify` fail bytecode validation with the
    /// feature off, which is the point.
    V2ForbiddenFeature,
    /// **V3** — more than one linear memory, a shared memory, or a declared
    /// memory maximum exceeding the configured memory ceiling.
    V3MemoryShape,
    /// **V4** — structural resource-bomb heuristics: function count, local
    /// counts, table sizes, custom-section size beyond published limits.
    V4ResourceBomb,
}

#[derive(Debug, Clone)]
pub struct Violation {
    pub code: ViolationCode,
    pub detail: String,
    /// The offending import or export, when the rule is about one.
    pub subject: Option<String>,
}

impl Violation {
    pub(super) fn new(code: ViolationCode, detail: impl Into<String>) -> Self {
        Violation {
            code,
            detail: detail.into(),
            subject: None,
        }
    }
    pub(super) fn about(
        code: ViolationCode,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Violation {
            code,
            detail: detail.into(),
            subject: Some(subject.into()),
        }
    }
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.detail)
    }
}

/// Capabilities established while checking guest entry points.
#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    optional_exports: Vec<&'static str>,
    application: bool,
    runtime: bool,
}

impl ValidationReport {
    pub(super) fn record_optional(&mut self, name: &'static str) {
        match name {
            exports::INITIALIZE => self.application = true,
            exports::INITIALIZE_RUNTIME => self.runtime = true,
            _ => {}
        }
        self.optional_exports.push(name);
    }

    /// Optional ABI names for diagnostics, in registry order.
    pub fn optional_exports(&self) -> &[&'static str] {
        &self.optional_exports
    }

    /// Whether the application has an explicit initializer.
    pub fn has_initialize(&self) -> bool {
        self.application
    }

    /// Shared runtimes require separate runtime and application stages.
    pub fn supports_shared_initialization(&self) -> bool {
        self.runtime && self.application
    }
}

/// Keep the primary refusal deterministic even if structural scanning
/// discovers many later errors before the bytecode validator runs.
#[derive(PartialOrd, Ord, PartialEq, Eq, Copy, Clone)]
enum Priority {
    Mode,
    Feature,
    Shape,
    Interface,
    Structure,
    MemoryLimit,
}

#[derive(Default)]
pub(super) struct Diagnostics(Vec<(Priority, Violation)>);

impl Diagnostics {
    const MAX_ISSUES: usize = 32;
    const MAX_FIELD_BYTES: usize = 1024;

    pub(super) fn push(&mut self, violation: Violation) {
        use ViolationCode::*;
        let priority = match violation.code {
            LocalDebugArtifact => Priority::Mode,
            NonReplayable | V2ForbiddenFeature => Priority::Feature,
            V3MemoryShape => Priority::Shape,
            V1UndeclaredImport | V1SignatureMismatch | V1MissingExport => Priority::Interface,
            V4ResourceBomb => Priority::Structure,
        };
        self.record(priority, violation);
    }

    pub(super) fn memory_limit(&mut self, violation: Violation) {
        self.record(Priority::MemoryLimit, violation);
    }

    fn record(&mut self, priority: Priority, mut violation: Violation) {
        let index = self.0.partition_point(|(rank, _)| *rank <= priority);
        if index >= Self::MAX_ISSUES {
            return;
        }
        if self.0.len() == Self::MAX_ISSUES {
            self.0.pop();
        }
        fn bound(field: &mut String) {
            if field.len() > Diagnostics::MAX_FIELD_BYTES {
                let mut end = Diagnostics::MAX_FIELD_BYTES;
                while !field.is_char_boundary(end) {
                    end -= 1;
                }
                *field = field[..end].to_owned();
            }
        }
        bound(&mut violation.detail);
        if let Some(subject) = &mut violation.subject {
            bound(subject);
        }
        self.0.insert(index, (priority, violation));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn into_violations(self) -> Vec<Violation> {
        self.0.into_iter().map(|(_, issue)| issue).collect()
    }
}
