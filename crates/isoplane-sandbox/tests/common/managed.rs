use super::Recorder;
use isoplane_sandbox::wasm_sandbox::{GuestFile, GuestFileSystem};

pub fn probe_files(name: &str) -> GuestFileSystem {
    let files = isoplane_fixtures::managed_probe(name)
        .into_iter()
        .map(|file| GuestFile {
            path: file.path,
            bytes: file.bytes.into(),
            modified_ns: 0,
        })
        .collect();
    GuestFileSystem::new(files).expect("valid managed probe files")
}

impl Recorder {
    pub fn take_ready(
        &self,
        dispatch: u64,
    ) -> Option<(u64, isoplane_contracts::guest::result::ResultRecord)> {
        let mut slices = self.ready_slices.lock();
        if let Some(index) = slices.iter().position(|(owner, _)| *owner == dispatch) {
            let (_, future) = slices
                .remove(index)
                .expect("the matching slice is in the queue");
            return Some((
                future,
                isoplane_contracts::guest::result::ResultRecord::Ok(Vec::new()),
            ));
        }
        self.response_writes
            .lock()
            .pop_front()
            .map(|(future, bytes)| {
                (
                    future,
                    isoplane_contracts::guest::result::ResultRecord::Ok(
                        postcard::to_allocvec(&bytes).expect("write byte count"),
                    ),
                )
            })
    }
}
