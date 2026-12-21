use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::{Manifest, PreparedError, PreparedPayload, Result, PAYLOAD_NAMES};

/// A bounded advisory read for one fixed payload; offsets and lengths are bytes.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ReadAhead {
    /// Index in the native-code, baseline, state payload order.
    pub payload: PreparedPayload,
    /// Byte offset from the beginning of the payload.
    pub offset_bytes: u64,
    /// Number of bytes to advise.
    pub length_bytes: u64,
}

/// A caller can advise the whole verified image. Learned hints only apply
/// to files that still back it. Native code already has a private copy.
pub(super) struct ReadAheadSources<'a> {
    files: [Option<&'a File>; 3],
    lengths: [u64; 3],
}

impl<'a> ReadAheadSources<'a> {
    pub(super) fn new(baseline: &'a File, state: &'a File, manifest: &Manifest) -> Self {
        Self {
            files: [None, Some(baseline), Some(state)],
            lengths: manifest.files.each_ref().map(|record| record.bytes),
        }
    }

    fn ordered<'h>(
        &self,
        hints: impl Iterator<Item = &'h ReadAhead>,
    ) -> Result<[Vec<Range<u64>>; 3]> {
        let mut ordered: [Vec<_>; 3] = Default::default();
        for hint in hints {
            let index = hint.payload.index();
            let end = hint
                .offset_bytes
                .checked_add(hint.length_bytes)
                .ok_or(PreparedError::Invalid("read-ahead overflow"))?;
            if hint.length_bytes == 0 || end > self.lengths[index] {
                return Err(PreparedError::Invalid(
                    "read-ahead is empty or exceeds payload",
                ));
            }
            ordered[index].push(hint.offset_bytes..end);
        }
        for ranges in &mut ordered {
            ranges.sort_unstable_by_key(|range| range.start);
            if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
                return Err(PreparedError::Invalid("overlapping read-ahead ranges"));
            }
        }
        Ok(ordered)
    }

    #[tracing::instrument(name = "template_read_ahead", skip_all, fields(ranges = ranges.len()))]
    pub(super) fn advise(&self, ranges: &[ReadAhead]) -> Result<()> {
        // Validate the whole request before issuing the first hint.
        for (index, ranges) in self.ordered(ranges.iter())?.into_iter().enumerate() {
            if let Some(file) = self.files[index] {
                for range in ranges {
                    advise_file(file, Path::new(PAYLOAD_NAMES[index]), &range)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn select(&self, directory: &Path, hints: &[ReadAhead]) -> Result<WorkingSet> {
        let backed = hints
            .iter()
            .filter(|hint| self.files[hint.payload.index()].is_some());
        let mut pages = Vec::new();
        for (index, ranges) in self.ordered(backed)?.into_iter().enumerate() {
            let Some(source) = self.files[index] else {
                continue;
            };
            if ranges.is_empty() {
                continue;
            }
            // Sparse baseline bytes are already in memory on the copying platforms.
            #[cfg(not(target_os = "linux"))]
            if index == PreparedPayload::Baseline.index() {
                continue;
            }
            let path = directory.join(PAYLOAD_NAMES[index]);
            let file = source.try_clone().map_err(|source| PreparedError::Io {
                operation: "retain prefetch file",
                path: path.clone(),
                source,
            })?;
            pages.push(Pages { ranges, file, path });
        }
        Ok(WorkingSet(pages))
    }
}

#[cfg(target_os = "linux")]
fn advise_file(file: &File, path: &Path, range: &Range<u64>) -> Result<()> {
    use std::os::fd::AsRawFd;
    let (Ok(offset), Ok(length)) = (
        libc::off_t::try_from(range.start),
        libc::off_t::try_from(range.end - range.start),
    ) else {
        return Err(PreparedError::Invalid("read-ahead exceeds platform limit"));
    };
    // SAFETY: the descriptor is retained and the range was checked against the verified length.
    let result =
        unsafe { libc::posix_fadvise(file.as_raw_fd(), offset, length, libc::POSIX_FADV_WILLNEED) };
    if result != 0 {
        return Err(PreparedError::Io {
            operation: "advise payload read-ahead",
            path: path.to_owned(),
            source: io::Error::from_raw_os_error(result),
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn advise_file(_file: &File, _path: &Path, _range: &Range<u64>) -> Result<()> {
    Err(PreparedError::Invalid(
        "read-ahead is unsupported on this platform",
    ))
}

/// Only selected ranges and their backing files follow a template into
/// activation. The verifier can release the remaining files immediately.
pub(in crate::wasm_sandbox::image) struct WorkingSet(Vec<Pages>);

struct Pages {
    ranges: Vec<Range<u64>>,
    file: File,
    path: PathBuf,
}

impl WorkingSet {
    fn ranges(&self) -> impl Iterator<Item = (&Pages, &Range<u64>)> {
        self.0
            .iter()
            .flat_map(|pages| pages.ranges.iter().map(move |range| (pages, range)))
    }

    /// Linux advises the kernel asynchronously. Other platforms warm the
    /// same selection with positioned reads through a bounded buffer.
    pub(in crate::wasm_sandbox::image) fn warm(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        let mode = "fadvise_willneed";
        #[cfg(not(target_os = "linux"))]
        let mode = "file_range_read";
        let _span = tracing::info_span!(
            "template_warm",
            total_bytes = self.total_bytes(),
            mode = mode
        )
        .entered();
        if self.0.is_empty() {
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        let mut scratch = vec![0; 64 * 1024];
        for (pages, range) in self.ranges() {
            #[cfg(target_os = "linux")]
            advise_file(&pages.file, &pages.path, range)?;
            #[cfg(not(target_os = "linux"))]
            read_range(&pages.file, range.clone(), &mut scratch).map_err(|source| {
                PreparedError::Io {
                    operation: "prefetch complete payload",
                    path: pages.path.clone(),
                    source,
                }
            })?;
        }
        Ok(())
    }

    fn total_bytes(&self) -> u64 {
        self.ranges()
            .map(|(_, range)| range.end - range.start)
            .sum()
    }
}

#[cfg(test)]
fn read_payload(file: &File, length_bytes: u64, scratch: &mut [u8]) -> io::Result<()> {
    read_range(file, 0..length_bytes, scratch)
}

#[cfg(any(test, not(target_os = "linux")))]
fn read_range(file: &File, range: Range<u64>, scratch: &mut [u8]) -> io::Result<()> {
    #[cfg(windows)]
    let reader = independent_reader(file)?;
    let mut offset_bytes = range.start;
    while offset_bytes < range.end {
        let count = (range.end - offset_bytes).min(scratch.len() as u64) as usize;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut scratch[..count], offset_bytes);
        #[cfg(windows)]
        let read =
            std::os::windows::fs::FileExt::seek_read(&reader, &mut scratch[..count], offset_bytes);
        match read {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(count) => offset_bytes += count as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn independent_reader(file: &File) -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        ReOpenFile, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    // Windows positioned reads move the cursor. Reopening the verified handle
    // preserves file identity while giving prefetch its own cursor.
    // SAFETY: `file` keeps the original handle valid throughout this call.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a new owned handle, transferred to File once.
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn prefetch_reads_through_the_last_partial_chunk_without_moving_the_file_cursor(
    ) -> io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new()?;
        let file = temporary.as_file_mut();
        file.write_all(b"abcdefghijklmnopq")?;
        file.rewind()?;
        let mut scratch = [0; 8];
        read_payload(file, 17, &mut scratch)?;
        assert_eq!(
            scratch[0], b'q',
            "prefetch must read the final partial chunk"
        );
        assert_eq!(
            file.stream_position()?,
            0,
            "prefetch must not move a shared descriptor cursor"
        );
        Ok(())
    }

    #[test]
    fn prefetch_refuses_an_incomplete_payload() -> io::Result<()> {
        let temporary = tempfile::NamedTempFile::new()?;
        let file = temporary.as_file();
        let error = read_payload(file, 1, &mut [0; 8])
            .expect_err("a missing payload byte must fail prefetch");
        assert_eq!(
            error.kind(),
            io::ErrorKind::UnexpectedEof,
            "truncated payloads must fail before activation"
        );
        Ok(())
    }
    #[test]
    fn a_range_reads_only_its_selected_bytes_without_moving_the_cursor() -> io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new()?;
        let file = temporary.as_file_mut();
        file.write_all(b"abcdefghijklmnopq")?;
        file.rewind()?;
        let mut scratch = [b'!'; 8];
        read_range(file, 3..7, &mut scratch)?;
        assert_eq!(
            &scratch, b"defg!!!!",
            "range reads must respect both selected boundaries"
        );
        assert_eq!(
            file.stream_position()?,
            0,
            "range reads must preserve the shared cursor"
        );
        Ok(())
    }

    fn payloads() -> [tempfile::NamedTempFile; 3] {
        std::array::from_fn(|_| {
            let mut file = tempfile::NamedTempFile::new().expect("payload");
            file.write_all(b"abcdefghijklmnopq").expect("payload bytes");
            file
        })
    }

    fn select(files: &[tempfile::NamedTempFile; 3], hints: &[ReadAhead]) -> Result<WorkingSet> {
        ReadAheadSources {
            files: files.each_ref().map(|file| Some(file.as_file())),
            lengths: files
                .each_ref()
                .map(|file| file.as_file().metadata().unwrap().len()),
        }
        .select(Path::new("test-payloads"), hints)
    }

    fn native_range(offset_bytes: u64, length_bytes: u64) -> ReadAhead {
        ReadAhead {
            payload: PreparedPayload::Native,
            offset_bytes,
            length_bytes,
        }
    }

    #[test]
    fn selection_refuses_empty_ranges() {
        let files = payloads();
        assert!(
            matches!(
                select(&files, &[native_range(0, 0)]),
                Err(PreparedError::Invalid(_))
            ),
            "an empty learned range must be refused"
        );
    }

    #[test]
    fn selection_refuses_overflowing_ranges() {
        let files = payloads();
        assert!(
            matches!(
                select(&files, &[native_range(u64::MAX, 1)]),
                Err(PreparedError::Invalid(_))
            ),
            "a learned range end must not overflow"
        );
    }

    #[test]
    fn selection_refuses_ranges_beyond_the_payload() {
        let files = payloads();
        assert!(
            matches!(
                select(&files, &[native_range(16, 2)]),
                Err(PreparedError::Invalid(_))
            ),
            "a learned range must fit the verified file"
        );
    }

    #[test]
    fn selection_refuses_overlaps_even_when_input_is_unordered() {
        let files = payloads();
        assert!(
            matches!(
                select(&files, &[native_range(5, 4), native_range(3, 4)]),
                Err(PreparedError::Invalid(_))
            ),
            "overlapping learned ranges must be refused regardless of input order"
        );
    }

    #[test]
    fn selection_accepts_adjacent_ranges_and_omits_unselected_bytes() {
        let files = payloads();
        let selected =
            select(&files, &[native_range(3, 1), native_range(1, 2)]).expect("adjacent ranges");
        assert_eq!(
            selected
                .ranges()
                .map(|(_, range)| range.clone())
                .collect::<Vec<_>>(),
            [1..3, 3..4],
            "warming must visit exactly the selected ranges in order"
        );
        assert_eq!(
            selected.total_bytes(),
            3,
            "account for only the selected bytes"
        );
        files[0]
            .as_file()
            .set_len(4)
            .expect("remove unselected suffix");
        for file in &files[1..] {
            file.as_file()
                .set_len(0)
                .expect("remove unselected payload");
        }
        selected
            .warm()
            .expect("warming must not touch unselected payloads or suffix bytes");
    }
}
