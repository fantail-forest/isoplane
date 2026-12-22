//! Interpret the linked signature before any guest memory is borrowed.
use crate::wasm_sandbox::abi::DeclaredImport;
use isoplane_contracts::guest::{
    imports::{BufSpec, HostImport, ImportDef},
    native_io::canonical::{Definition, MAX_ARGUMENTS},
};

pub(in crate::wasm_sandbox) struct HostCall<'a> {
    pub(super) operation: HostImport,
    pub(super) arguments: Arguments<'a>,
}

pub(super) enum Arguments<'a> {
    Native(&'static Definition, &'a [u64]),
    Service([u64; 3], Buffer),
}

pub(super) enum Buffer {
    None,
    Input(u32, usize),
    Output(u32, usize),
}

impl<'a> HostCall<'a> {
    /// The linker checked the declaration fits in the fixed argument array.
    /// The service remains authoritative for access to the indicated window.
    pub(in crate::wasm_sandbox) fn linked(
        import: DeclaredImport,
        words: &'a [u64; MAX_ARGUMENTS],
    ) -> Self {
        match import {
            DeclaredImport::Native(pal) => Self {
                operation: pal.operation.service,
                arguments: Arguments::Native(pal.operation, &words[..pal.sig().params.len()]),
            },
            DeclaredImport::Service(def) => {
                let (scalars, buffer) = split(def, &words[..def.sig.params.len()]);
                Self {
                    operation: def.operation,
                    arguments: Arguments::Service(scalars, buffer),
                }
            }
        }
    }
}

/// Non-buffer parameters stay in declaration order.
fn split(def: &ImportDef, words: &[u64]) -> ([u64; 3], Buffer) {
    let (before, after, buffer) = if let Some(i) = ptr_index(def) {
        let ptr = words[i] as u32;
        let len = words[i + 1] as usize;
        let buffer = if matches!(def.buf, BufSpec::In(_)) {
            Buffer::Input(ptr, len)
        } else {
            Buffer::Output(ptr, len)
        };
        (&words[..i], &words[i + 2..], buffer)
    } else {
        (words, &[][..], Buffer::None)
    };
    let mut scalars = [0; 3];
    for (slot, value) in scalars.iter_mut().zip(before.iter().chain(after)) {
        *slot = *value;
    }
    (scalars, buffer)
}

fn ptr_index(def: &ImportDef) -> Option<usize> {
    match def.buf {
        BufSpec::None => None,
        BufSpec::In(i) | BufSpec::Out(i) => Some(i as usize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::guest::imports::{lookup, Ty, IMPORTS};

    fn def(name: &str) -> &'static ImportDef {
        lookup(name).expect("the import is in the table")
    }

    #[test]
    fn scalars_skip_the_buffer_pair() {
        assert_eq!(
            split(def("log_emit"), &[3, 1024, 16]).0,
            [3, 0, 0],
            "log_emit(level, ptr, len): the level is the only scalar"
        );
        assert_eq!(
            split(def("http_body_read"), &[7, 65536]).0,
            [7, 65536, 0],
            "http_body_read(handle, max) carries no buffer, so both are scalars"
        );
    }

    #[test]
    fn every_declared_buffer_is_a_readable_i32_pair() {
        for def in IMPORTS {
            if let Some(i) = ptr_index(def) {
                let p = def.sig.params;
                assert!(
                    p.len() >= i + 2 && p[i] == Ty::I32 && p[i + 1] == Ty::I32,
                    "{}: BufSpec points at param {i} but the signature is {:?}, so the engine \
                     would read a scalar as a pointer",
                    def.name,
                    p
                );
            }
        }
    }
}
