//! Admission and the linker see exactly the same build-specific signatures.
//! The selected declaration, not a module or field string, follows every call.
use isoplane_contracts::guest::{
    imports::{ImportDef, Sig, HOST_MODULE, IMPORTS},
    pal::{PalDef, PAL_IMPORTS},
};

#[derive(Clone, Copy)]
pub(in crate::wasm_sandbox) enum DeclaredImport {
    Service(&'static ImportDef),
    Native(&'static PalDef),
}

impl DeclaredImport {
    pub(in crate::wasm_sandbox) fn all() -> impl Iterator<Item = Self> {
        IMPORTS
            .iter()
            .map(Self::Service)
            .chain(PAL_IMPORTS.iter().map(Self::Native))
    }

    pub(in crate::wasm_sandbox) fn lookup(module: &str, field: &str) -> Option<Self> {
        Self::all().find(|import| {
            let (owner, name, _) = import.declaration();
            owner == module && name == field
        })
    }

    pub(in crate::wasm_sandbox) fn declaration(self) -> (&'static str, &'static str, Sig) {
        match self {
            Self::Service(def) => (HOST_MODULE, def.name, def.sig),
            Self::Native(def) => (def.module, def.func, def.sig()),
        }
    }
}
