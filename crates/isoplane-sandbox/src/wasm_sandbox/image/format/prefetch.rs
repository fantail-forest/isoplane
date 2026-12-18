use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use super::{PreparedError, Result, PAYLOAD_NAMES};

/// Only selected ranges and their backing files follow a template into
/// activation. The verifier can release the remaining files immediately.
pub(in crate::wasm_sandbox::image) struct WorkingSet(Vec<Pages>);

struct Pages {
    ranges: Vec<std::ops::Range<u64>>,
    file: File,
    path: PathBuf,
}

impl WorkingSet {
    pub(super) fn select(
        sources: [Option<&File>; 3],
        directory: &Path,
        hints: &[super::ReadAhead],
    ) -> Result<Self> {
        let mut pages = Vec::new();
        for (index, source) in sources.into_iter().enumerate() {
            let Some(source) = source else { continue };
            let mut ranges = hints
                .iter()
                .filter(|hint| hint.payload.index() == index)
                .map(|hint| {
                    let end = hint
                        .offset_bytes
                        .checked_add(hint.length_bytes)
                        .ok_or(PreparedError::Invalid("learned prefetch overflow"))?;
                    Ok(hint.offset_bytes..end)
                })
                .collect::<Result<Vec<_>>>()?;
            if ranges.is_empty() {
                continue;
            }
            let path = directory.join(PAYLOAD_NAMES[index]);
            let length = source
                .metadata()
                .map_err(|source| PreparedError::Io {
                    operation: "size prefetch file",
                    path: path.clone(),
                    source,
                })?
                .len();
            ranges.sort_unstable_by_key(|range| range.start);
            if ranges
                .iter()
                .any(|range| range.is_empty() || range.end > length)
            {
                return Err(PreparedError::Invalid("learned prefetch exceeds payload"));
            }
            if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
                return Err(PreparedError::Invalid("overlapping learned prefetch"));
            }
            // Check every range even when subsequent activations read
            // their sparse baseline directly from the verified bytes.
            #[cfg(not(target_os = "linux"))]
            if index == super::PreparedPayload::Baseline.index() {
                continue;
            }
            let file = source.try_clone().map_err(|source| PreparedError::Io {
                operation: "retain prefetch file",
                path: path.clone(),
                source,
            })?;
            pages.push(Pages { ranges, file, path });
        }
        Ok(Self(pages))
    }

    /// Asks the kernel to bring the learned ranges into the page cache. It
    /// reads ahead asynchronously and skips pages already resident, so warming
    /// a resident template costs microseconds and copies nothing.
    #[cfg(target_os = "linux")]
    pub(in crate::wasm_sandbox::image) fn warm(&self) -> Result<()> {
        use std::os::fd::AsRawFd;
        let _span = tracing::info_span!(
            "template_warm",
            total_bytes = self.total_bytes(),
            mode = "fadvise_willneed"
        )
        .entered();
        for payload in &self.0 {
            for range in &payload.ranges {
                let (Ok(offset), Ok(length)) = (
                    libc::off_t::try_from(range.start),
                    libc::off_t::try_from(range.end - range.start),
                ) else {
                    return Err(PreparedError::Invalid(
                        "learned prefetch exceeds platform limit",
                    ));
                };
                // SAFETY: the descriptor is retained and the range was checked
                // against the payload's recorded length in `select`.
                let result = unsafe {
                    libc::posix_fadvise(
                        payload.file.as_raw_fd(),
                        offset,
                        length,
                        libc::POSIX_FADV_WILLNEED,
                    )
                };
                if result != 0 {
                    return Err(PreparedError::Io {
                        operation: "advise payload read-ahead",
                        path: payload.path.clone(),
                        source: io::Error::from_raw_os_error(result),
                    });
                }
            }
        }
        Ok(())
    }

    /// Reads the learned ranges through a bounded scratch buffer, which warms
    /// the file cache on a platform with no read-ahead advice.
    #[cfg(not(target_os = "linux"))]
    pub(in crate::wasm_sandbox::image) fn warm(&self) -> Result<()> {
        let _span = tracing::info_span!(
            "template_warm",
            total_bytes = self.total_bytes(),
            mode = "file_range_read"
        )
        .entered();
        if self.0.is_empty() {
            return Ok(());
        }
        let mut scratch = vec![0; 64 * 1024];
        for payload in &self.0 {
            for range in &payload.ranges {
                read_range(&payload.file, range.clone(), &mut scratch).map_err(|source| {
                    PreparedError::Io {
                        operation: "prefetch complete payload",
                        path: payload.path.clone(),
                        source,
                    }
                })?;
            }
        }
        Ok(())
    }

    fn total_bytes(&self) -> u64 {
        self.0
            .iter()
            .flat_map(|p| &p.ranges)
            .map(|r| r.end - r.start)
            .sum()
    }
}

#[cfg(test)]
fn read_payload(file: &File, length_bytes: u64, scratch: &mut [u8]) -> io::Result<()> {
    read_range(file, 0..length_bytes, scratch)
}

#[cfg(any(test, not(target_os = "linux")))]
fn read_range(file: &File, range: std::ops::Range<u64>, scratch: &mut [u8]) -> io::Result<()> {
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

    fn select(
        files: &[tempfile::NamedTempFile; 3],
        hints: &[super::super::ReadAhead],
    ) -> Result<WorkingSet> {
        WorkingSet::select(
            files.each_ref().map(|file| Some(file.as_file())),
            Path::new("test-payloads"),
            hints,
        )
    }

    fn native_range(offset_bytes: u64, length_bytes: u64) -> super::super::ReadAhead {
        super::super::ReadAhead {
            payload: super::super::PreparedPayload::Native,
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
            selected.total_bytes(),
            3,
            "warming must cover only the selected bytes"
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
