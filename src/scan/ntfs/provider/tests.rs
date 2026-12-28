//! Unit tests for NTFS provider root identity and scanning.
#[cfg(any(windows, target_os = "linux"))]
use super::identity::*;
#[cfg(any(windows, target_os = "linux"))]
use super::*;

#[cfg(all(test, windows))]
#[expect(
    clippy::module_inception,
    reason = "preserves existing scan::ntfs::provider::tests paths"
)]
mod tests {
    use super::*;

    // Query the retained volume object directly. This is a diagnostic only:
    // comparing two records cannot establish a consistent live snapshot.
    fn fixture_ntfs_record(
        volume: &ntfs_mft::Volume,
        reference: u64,
        record_size: usize,
    ) -> io::Result<Vec<u8>> {
        use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::{ERROR_IO_PENDING, GetLastError},
            System::{
                IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED},
                Ioctl::FSCTL_GET_NTFS_FILE_RECORD,
                Threading::CreateEventW,
            },
        };

        let size = record_size
            .checked_add(12)
            .filter(|&size| size <= 1024 * 1024)
            .ok_or_else(|| io::Error::other("invalid NTFS record size"))?;
        let mut output = vec![0u8; size];
        let input = reference & 0x0000_ffff_ffff_ffff;
        // SAFETY: an event is created without a name or security attributes.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this newly created handle is owned exactly once.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let mut overlapped = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let mut returned = 0u32;
        let handle = volume.as_handle().as_raw_handle();
        // SAFETY: the handle is borrowed and all buffers and the event remain
        // alive until the synchronous completion wait below returns.
        let success = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_NTFS_FILE_RECORD,
                (&input as *const u64).cast(),
                std::mem::size_of::<u64>() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut returned,
                &mut overlapped,
            )
        };
        if success == 0 {
            // SAFETY: GetLastError reads the current thread's last error.
            if unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the operation and its buffers are still live; wait for
            // completion before releasing them.
            if unsafe { GetOverlappedResult(handle, &overlapped, &mut returned, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let returned = returned as usize;
        if returned < 12 || returned > output.len() {
            return Err(io::Error::other("invalid NTFS record response length"));
        }
        let actual = u64::from_le_bytes(output[..8].try_into().unwrap());
        let length = u32::from_le_bytes(output[8..12].try_into().unwrap()) as usize;
        if actual & 0x0000_ffff_ffff_ffff != input
            || length != record_size
            || length < 18
            || length > returned - 12
        {
            return Err(io::Error::other(
                "NTFS record response does not match request",
            ));
        }
        let sequence = u16::from_le_bytes(output[28..30].try_into().unwrap());
        if sequence != (reference >> 48) as u16 {
            return Err(io::Error::other(
                "NTFS record sequence does not match request",
            ));
        }
        Ok(output[12..12 + length].to_vec())
    }

    fn query_dos_device(name: &[u16]) -> io::Result<Option<Vec<u16>>> {
        use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
        let mut buffer = vec![0u16; 32768];
        // SAFETY: name is NUL-terminated and buffer is writable for its length.
        let length =
            unsafe { QueryDosDeviceW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(2) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let end = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(length as usize);
        buffer.truncate(end);
        Ok(Some(buffer))
    }

    struct TemporaryDosAlias {
        name: Vec<u16>,
        targets: Vec<Vec<u16>>,
    }

    impl TemporaryDosAlias {
        fn unused() -> io::Result<(Self, char)> {
            for letter in (b'D'..=b'Z').rev() {
                let name: Vec<_> = format!("{}:\0", char::from(letter))
                    .encode_utf16()
                    .collect();
                if query_dos_device(&name)?.is_none() {
                    return Ok((
                        Self {
                            name,
                            targets: Vec::new(),
                        },
                        char::from(letter),
                    ));
                }
            }
            Err(io::Error::other("no unused DOS drive alias"))
        }

        fn push(&mut self, mut target: Vec<u16>) -> io::Result<()> {
            use windows_sys::Win32::Storage::FileSystem::{
                DDD_NO_BROADCAST_SYSTEM, DDD_RAW_TARGET_PATH, DefineDosDeviceW,
            };
            if query_dos_device(&self.name)?.is_some() {
                return Err(io::Error::other("DOS drive alias is already occupied"));
            }
            target.push(0);
            // SAFETY: name and target are NUL-terminated and live for the call.
            if unsafe {
                DefineDosDeviceW(
                    DDD_RAW_TARGET_PATH | DDD_NO_BROADCAST_SYSTEM,
                    self.name.as_ptr(),
                    target.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.targets.push(target);
            Ok(())
        }

        fn remove_last(&mut self) -> io::Result<()> {
            use windows_sys::Win32::Storage::FileSystem::{
                DDD_EXACT_MATCH_ON_REMOVE, DDD_NO_BROADCAST_SYSTEM, DDD_RAW_TARGET_PATH,
                DDD_REMOVE_DEFINITION, DefineDosDeviceW,
            };
            let Some(target) = self.targets.last() else {
                return Ok(());
            };
            // SAFETY: this NUL-terminated mapping was created by the test;
            // exact matching avoids removing an unrelated mapping.
            if unsafe {
                DefineDosDeviceW(
                    DDD_REMOVE_DEFINITION
                        | DDD_EXACT_MATCH_ON_REMOVE
                        | DDD_RAW_TARGET_PATH
                        | DDD_NO_BROADCAST_SYSTEM,
                    self.name.as_ptr(),
                    target.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.targets.pop();
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            while !self.targets.is_empty() {
                self.remove_last()?;
            }
            if query_dos_device(&self.name)?.is_some() {
                return Err(io::Error::other("DOS drive alias remains occupied"));
            }
            Ok(())
        }
    }

    impl Drop for TemporaryDosAlias {
        fn drop(&mut self) {
            let _ = self.clear();
        }
    }

    fn device_for_immediate_child(root: &std::fs::File) -> io::Result<Vec<u16>> {
        let mut path = windows_device_path(root)?;
        let separator = path
            .iter()
            .rposition(|unit| *unit == u16::from(b'\\'))
            .ok_or_else(|| io::Error::other("NTFS root device path has no parent"))?;
        path.truncate(separator);
        Ok(path)
    }

    #[test]
    fn root_device_proof_rejects_a_different_file_reference() {
        let temp = tempfile::tempdir().unwrap();
        let root = native::open_mft_root(temp.path()).unwrap();
        let (observed, issues) = native::observe_mft_root(temp.path(), &root).unwrap();
        assert!(issues.is_empty());
        let object = observed.object.unwrap();
        verify_windows_root_volume(&root, &root, object).unwrap();
        let other = ObjectId {
            file: object.file ^ 1,
            ..object
        };
        assert!(verify_windows_root_volume(&root, &root, other).is_err());
    }

    #[test]
    fn root_device_proof_rejects_renamed_or_replaced_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("root");
        std::fs::create_dir(&path).unwrap();
        let root = native::open_mft_root(&path).unwrap();
        let expected = native::observe_mft_root(&path, &root)
            .unwrap()
            .0
            .object
            .unwrap();
        verify_windows_root_path(&root, &path, expected).unwrap();
        std::fs::rename(&path, temp.path().join("moved")).unwrap();
        assert!(verify_windows_root_path(&root, &path, expected).is_err());
        std::fs::create_dir(&path).unwrap();
        assert!(verify_windows_root_path(&root, &path, expected).is_err());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and raw NTFS volume access"]
    fn live_root_device_proof_matches_pinned_volume() {
        let root_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let root = native::open_mft_root(&root_path).unwrap();
        let (observation, _) = native::observe_mft_root(&root_path, &root).unwrap();
        let volume = volume_for(&root_path).unwrap();
        let pinned = volume.pinned_source().unwrap().open().unwrap();
        let object = observation.object.unwrap();
        verify_windows_root_volume(&pinned, &root, object).unwrap();
        let wrong_reference = ObjectId {
            file: object.file ^ 1,
            ..object
        };
        assert!(verify_windows_root_volume(&pinned, &root, wrong_reference).is_err());
    }

    #[test]
    #[ignore = "requires two mounted NTFS clones, raw access, and an unused DOS drive alias"]
    fn live_root_device_proof_rejects_cloned_volume() {
        let first_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_A").unwrap());
        let second_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_B").unwrap());
        assert_eq!(
            first_path.file_name(),
            Some(std::ffi::OsStr::new("fixture"))
        );
        assert_eq!(first_path.file_name(), second_path.file_name());
        assert!(
            first_path
                .parent()
                .is_some_and(|parent| parent.parent().is_none())
        );
        assert!(
            second_path
                .parent()
                .is_some_and(|parent| parent.parent().is_none())
        );
        let first_root = native::open_mft_root(&first_path).unwrap();
        let second_root = native::open_mft_root(&second_path).unwrap();
        let first_object = native::observe_mft_root(&first_path, &first_root)
            .unwrap()
            .0
            .object
            .unwrap();
        let second_object = native::observe_mft_root(&second_path, &second_root)
            .unwrap()
            .0
            .object
            .unwrap();
        assert_eq!(
            first_object, second_object,
            "fixture must preserve serial and reference"
        );
        assert_ne!(
            windows_device_path(&first_root).unwrap(),
            windows_device_path(&second_root).unwrap(),
            "fixture must use two distinct mounted devices"
        );
        let first_volume = volume_for(&first_path).unwrap();
        let second_volume = volume_for(&second_path).unwrap();
        let first_pinned = first_volume.pinned_source().unwrap().open().unwrap();
        let second_pinned = second_volume.pinned_source().unwrap().open().unwrap();
        verify_windows_root_volume(&first_pinned, &first_root, first_object).unwrap();
        verify_windows_root_volume(&second_pinned, &second_root, second_object).unwrap();
        for error in [
            verify_windows_root_volume(&first_pinned, &second_root, second_object).unwrap_err(),
            verify_windows_root_volume(&second_pinned, &first_root, first_object).unwrap_err(),
        ] {
            assert_eq!(
                error.to_string(),
                "NTFS root and volume identities disagree"
            );
        }

        // Diverge the clone without changing the root reference or NTFS
        // serial. A later scan must not confuse these two generations simply
        // because their on-disk identifiers originated from the same image.
        let second_only = second_path.join("second-only.txt");
        std::fs::write(&second_only, b"different volume contents").unwrap();
        assert!(!first_path.join("second-only.txt").exists());
        assert_eq!(
            native::file_identity(&second_root).unwrap(),
            Some(first_object)
        );

        let first_device = device_for_immediate_child(&first_root).unwrap();
        let second_device = device_for_immediate_child(&second_root).unwrap();
        assert_ne!(first_device, second_device);
        let (mut alias, letter) = TemporaryDosAlias::unused().unwrap();
        let name = alias.name.clone();
        let alias_path = PathBuf::from(format!("{letter}:\\fixture"));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            alias.push(first_device.clone()).unwrap();
            assert_eq!(query_dos_device(&name).unwrap(), Some(first_device.clone()));
            verify_windows_root_path(&first_root, &alias_path, first_object).unwrap();
            let selection = std::sync::Arc::new(DirectRootSelection::capture(&alias_path).unwrap());
            let mut scoped = PinnedScopedIndex::open(&alias_path).unwrap();
            scoped.bind_selection(selection.clone()).unwrap();
            scoped.open_verified_volume().unwrap();
            alias.remove_last().unwrap();
            assert!(query_dos_device(&name).unwrap().is_none());
            alias.push(second_device.clone()).unwrap();
            assert_eq!(
                query_dos_device(&name).unwrap(),
                Some(second_device.clone())
            );
            let remapped = native::open_mft_root(&alias_path).unwrap();
            assert_eq!(
                native::file_identity(&remapped).unwrap(),
                Some(first_object)
            );
            assert!(alias_path.join("second-only.txt").exists());
            assert!(scoped.open_verified_volume().is_err());
            let second_scope = PinnedScopedIndex::open(&alias_path).unwrap();
            assert!(selection.verify_scope(&second_scope).is_err());
            let mut early_observation = false;
            let changed_before_start = scan_verified(
                &alias_path,
                None,
                2,
                |event| {
                    early_observation |= matches!(event, ScanEvent::Observed(_));
                    ControlFlow::Continue(())
                },
                Some(&selection),
            );
            assert_eq!(
                changed_before_start
                    .err()
                    .expect("replacement was accepted")
                    .to_string(),
                "NTFS scan root changed"
            );
            assert!(!early_observation);
            assert_eq!(
                verify_windows_root_path(&first_root, &alias_path, first_object)
                    .unwrap_err()
                    .to_string(),
                "NTFS scan root changed"
            );

            // Remap only after traversal has reported completion. The later
            // root check must still reject the generation and discard its
            // disk-backed stage, even though observations were published.
            alias.remove_last().unwrap();
            alias.push(first_device.clone()).unwrap();
            assert!(!alias_path.join("second-only.txt").exists());
            let staging = tempfile::tempdir().unwrap();
            let mut observed = false;
            let mut switched = false;
            let result = staged::scan_staged_verified(&alias_path, 2, staging.path(), |event| {
                observed |= matches!(event, ScanEvent::Observed(_));
                if matches!(event, ScanEvent::TraversalFinished) {
                    alias.remove_last().unwrap();
                    alias.push(second_device.clone()).unwrap();
                    assert_eq!(
                        query_dos_device(&name).unwrap(),
                        Some(second_device.clone())
                    );
                    switched = true;
                }
                ControlFlow::Continue(())
            });
            assert!(observed && switched);
            assert_eq!(
                result
                    .err()
                    .expect("remapped generation was accepted")
                    .to_string(),
                "NTFS scan root changed"
            );
            let stage_entries: Vec<_> = std::fs::read_dir(staging.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert!(
                stage_entries.is_empty() || stage_entries == [std::ffi::OsString::from("staging")],
                "unexpected stage files left behind: {stage_entries:?}"
            );
            let stage_subdir = staging.path().join("staging");
            if stage_subdir.exists() {
                assert_eq!(std::fs::read_dir(stage_subdir).unwrap().count(), 0);
            }

            alias.remove_last().unwrap();
            alias.push(first_device.clone()).unwrap();
            let mut foreground_switched = false;
            let result = scan_with_selection(&alias_path, None, 2, |event| {
                if matches!(event, ScanEvent::TraversalFinished) {
                    alias.remove_last().unwrap();
                    alias.push(second_device.clone()).unwrap();
                    foreground_switched = true;
                }
                ControlFlow::Continue(())
            });
            assert!(foreground_switched);
            assert_eq!(
                result
                    .err()
                    .expect("foreground accepted a replaced root")
                    .to_string(),
                "NTFS scan root changed"
            );
        }));
        let cleanup = alias.clear();
        if let Err(panic) = result {
            if let Err(error) = cleanup {
                eprintln!("DOS drive alias cleanup failed: {error}");
            }
            std::panic::resume_unwind(panic);
        }
        cleanup.unwrap();
    }

    #[test]
    #[ignore = "requires disposable NTFS fixture volume and elevated raw-volume access"]
    fn live_ntfs_scan_accounting_and_changed_sparse_evidence() {
        let first_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_A").unwrap());
        assert_eq!(
            first_path.file_name(),
            Some(std::ffi::OsStr::new("fixture"))
        );
        assert!(
            first_path
                .parent()
                .is_some_and(|parent| parent.parent().is_none())
        );
        let first_root = native::open_mft_root(&first_path).unwrap();
        let first_object = native::observe_mft_root(&first_path, &first_root)
            .unwrap()
            .0
            .object
            .unwrap();
        let first_volume = volume_for(&first_path).unwrap();

        // Exercise the real scan body behind the production safety gate on the
        // disposable volume. The fixture has two hard-linked file paths.
        let native = NativeSnapshotProvider
            .scan(&first_path, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let fields = |snapshot: &Snapshot| {
            snapshot
                .entries()
                .map(|entry| {
                    (
                        entry.path.clone(),
                        (entry.kind, entry.object, entry.observed_bytes.apparent),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let expected = fields(&native);
        assert_eq!(expected.len(), 3, "fixture root and two hard-link paths");
        let first_file = expected.get(&first_path.join("file.txt")).unwrap();
        let alias_file = expected.get(&first_path.join("alias.txt")).unwrap();
        assert_eq!(first_file.1, alias_file.1);
        assert!(first_file.1.is_some());
        for worker_limit in [1, 8] {
            let tree = scan_with_selection(&first_path, None, worker_limit, |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(fields(&tree.snapshot), expected);
            assert_eq!(tree.snapshot.root().coverage, Coverage::Partial);
            assert!(
                tree.snapshot
                    .issues()
                    .iter()
                    .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
            );
        }
        let staging = tempfile::tempdir().unwrap();
        let staged = staged::scan_staged_verified(&first_path, 2, staging.path(), |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let mut staged_fields = std::collections::BTreeMap::new();
        staged
            .stage
            .visit_nodes(|node| {
                if node.entry.kind == EntryKind::File {
                    assert_eq!(node.links, Some(2));
                } else if node.entry.kind == EntryKind::Directory {
                    assert_eq!(node.entry.coverage, Coverage::Partial);
                    assert!(node.retain_missing);
                }
                staged_fields.insert(
                    node.entry.path,
                    (
                        node.entry.kind,
                        node.entry.object,
                        node.entry.observed_bytes.apparent,
                    ),
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(staged_fields, expected);
        assert!(
            staged
                .issues
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        let volume_root = first_path.parent().unwrap();
        let mut verification_progress = Vec::new();
        let full = scan_with_selection(volume_root, None, 8, |event| {
            if let ScanEvent::MftProgress {
                processed,
                total,
                verifying: true,
            } = event
            {
                verification_progress.push((processed, total));
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(!verification_progress.is_empty());
        assert!(
            verification_progress
                .windows(2)
                .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1)
        );
        assert_eq!(
            verification_progress.last().unwrap().0,
            verification_progress.last().unwrap().1
        );
        let full_fields = fields(&full.snapshot);
        for path in [first_path.join("file.txt"), first_path.join("alias.txt")] {
            assert_eq!(full_fields.get(&path), expected.get(&path));
        }
        let many_links = volume_root.join("accounting/many-links");
        let linked: Vec<_> = full
            .snapshot
            .entries()
            .filter(|entry| entry.path.parent() == Some(many_links.as_path()))
            .collect();
        assert_eq!(
            linked.len(),
            21,
            "extension-record links must all be visible"
        );
        assert!(linked.iter().all(|entry| entry.object == linked[0].object));
        assert_eq!(full.snapshot.root().coverage, Coverage::Partial);
        assert!(
            full.snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        let raw = first_volume.raw_mft().unwrap();
        let pinned = first_volume.pinned_source().unwrap();
        let parallel = crate::scan::ntfs::compact::collect_parallel(
            &raw,
            raw.volume_serial(),
            2,
            &|| pinned.open().map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let linked_reference = u64::try_from(linked[0].object.unwrap().file).unwrap();
        let staged_with_enriched_data =
            staged::scan_staged_verified(volume_root, 2, staging.path(), |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        let mut staged_bytes = None;
        staged_with_enriched_data
            .stage
            .visit_nodes(|node| {
                if node.entry.path == many_links.join("original.txt") {
                    staged_bytes = Some(node.entry.observed_bytes);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(staged_bytes, Some(linked[0].observed_bytes));
        let (bulk_records, bulk_evidence) =
            crate::scan::ntfs::bulk::collect(&first_volume, &raw, raw.volume_serial(), |_, _| {
                ControlFlow::Continue(())
            })
            .unwrap();
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = hits.clone();
        ntfs::with_test_fresh_enrichment(
            move |entry, _| {
                if entry.file_reference.get() == linked_reference {
                    observed.set(observed.get() + 1);
                    // Enrichment can supply data stored outside the base. The
                    // verifier must use only its names, not replace the scan's data.
                    entry.real_size ^= 1;
                }
            },
            || {
                ntfs::verify_fresh_bulk_records(&raw, &bulk_records.entries, &bulk_evidence, || {
                    ControlFlow::Continue(())
                })
            },
        )
        .unwrap();
        assert!(hits.get() > 0, "staged enrichment hook was not reached");
        for change_metadata in [false, true] {
            let hits = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed = hits.clone();
            let result = ntfs::with_test_fresh_enrichment(
                move |entry, base| {
                    if entry.file_reference.get() == linked_reference {
                        observed.set(observed.get() + 1);
                        if change_metadata {
                            base[0] ^= 1;
                        } else {
                            entry.links = Box::default();
                            entry.file_name = ntfs_mft::NtfsName::from("");
                        }
                    }
                },
                || {
                    ntfs::verify_fresh_bulk_records(
                        &raw,
                        &bulk_records.entries,
                        &bulk_evidence,
                        || ControlFlow::Continue(()),
                    )
                },
            );
            let error = result.expect_err("staged verification accepted changed enrichment");
            assert!(hits.get() > 0, "staged enrichment hook was not reached");
            assert!(
                error.to_string().contains(if change_metadata {
                    "base record changed during link verification"
                } else {
                    "link names"
                }),
                "unexpected staged verification error: {error}"
            );
        }
        assert!(
            parallel.has_extension_record(linked_reference),
            "fixture did not create an MFT extension record"
        );
        let root_reference = u64::try_from(full.snapshot.root().object.unwrap().file).unwrap();
        let parallel_paths = parallel.paths_under(root_reference, volume_root).unwrap();
        parallel
            .verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(()))
            .unwrap();
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = hits.clone();
        ntfs::with_test_fresh_enrichment(
            move |entry, _| {
                if entry.file_reference.get() == linked_reference {
                    observed.set(observed.get() + 1);
                    entry.real_size ^= 1;
                }
            },
            || parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(())),
        )
        .unwrap();
        assert!(hits.get() > 0, "compact enrichment hook was not reached");
        let retained = parallel
            .bases
            .iter()
            .find(|base| base.reference == linked_reference)
            .unwrap();
        assert_eq!(
            retained
                .observation(&many_links.join("original.txt"), raw.volume_serial())
                .bytes,
            linked[0].observed_bytes
        );
        for change_metadata in [false, true] {
            let hits = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed = hits.clone();
            let result = ntfs::with_test_fresh_enrichment(
                move |entry, base| {
                    if entry.file_reference.get() == linked_reference {
                        observed.set(observed.get() + 1);
                        if change_metadata {
                            base[0] ^= 1;
                        } else {
                            entry.links = Box::default();
                            entry.file_name = ntfs_mft::NtfsName::from("");
                        }
                    }
                },
                || parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(())),
            );
            let error = result.expect_err("compact verification accepted changed enrichment");
            assert!(hits.get() > 0, "compact enrichment hook was not reached");
            assert!(
                error.to_string().contains(if change_metadata {
                    "base record changed during link verification"
                } else {
                    "link names changed during fresh verification"
                }),
                "unexpected compact verification error: {error}"
            );
        }
        assert_eq!(
            parallel
                .verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Break(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let mut verification_advanced = false;
        let stopped = parallel.verify_fresh(&raw, &parallel_paths, |processed, _| {
            if processed > 0 {
                verification_advanced = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(verification_advanced);
        assert_eq!(stopped.err().unwrap().kind(), io::ErrorKind::Interrupted);
        let old_link = many_links.join("link-00.txt");
        let renamed_link = many_links.join("renamed-link.txt");
        std::fs::rename(&old_link, &renamed_link).unwrap();
        let renamed =
            parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(()));
        std::fs::rename(&renamed_link, &old_link).unwrap();
        assert!(
            renamed.is_err(),
            "compact verification accepted a renamed link"
        );

        // The compact generation must not publish observations when a fresh
        // verification is cancelled or detects changed file metadata.
        let mut observed = false;
        let cancelled = scan_with_selection(volume_root, None, 1, |event| match event {
            ScanEvent::Observed(_) => {
                observed = true;
                ControlFlow::Continue(())
            }
            ScanEvent::MftProgress {
                verifying: true, ..
            } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        });
        assert_eq!(cancelled.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert!(!observed);
        let mut progressed = false;
        let cancelled_midway = scan_with_selection(volume_root, None, 1, |event| match event {
            ScanEvent::MftProgress {
                verifying: true,
                processed,
                ..
            } if processed > 0 => {
                progressed = true;
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        });
        assert!(progressed, "verification did not advance");
        assert_eq!(
            cancelled_midway.err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        std::fs::write(first_path.join("file.txt"), b"changed during verification").unwrap();
        let changed_verify =
            parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(()));
        std::fs::write(first_path.join("file.txt"), b"clone fixture").unwrap();
        assert_eq!(
            changed_verify
                .expect_err("changed compact generation was accepted")
                .to_string(),
            format!(
                "NTFS record {} changed during fresh verification",
                u64::try_from(first_file.1.unwrap().file).unwrap() & 0x0000_ffff_ffff_ffff
            )
        );

        // Real NTFS size semantics: compare every path and identity, each
        // claimed apparent size, and the supported allocation observations.
        // Unknown or partial evidence must stay explicit.
        let accounting = volume_root.join("accounting");
        let native_accounting = NativeSnapshotProvider
            .scan(&accounting, None, |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(matches!(
            native_accounting.root().observed_bytes.apparent,
            Bytes::Known(value) if value > 0
        ));
        let directory_object = native_accounting.root().object.unwrap();
        let directory_mft = first_volume.raw_mft().unwrap();
        let mut inspector = ntfs::MftInspector::new(&directory_mft).unwrap();
        let directory_entry = inspector
            .read_reference(
                &directory_mft,
                u64::try_from(directory_object.file).unwrap(),
            )
            .unwrap();
        let directory_evidence = inspector.inspect(&directory_entry);
        let direct = observation(
            &accounting,
            &directory_entry,
            &directory_evidence,
            directory_object.volume,
        );
        let compact =
            crate::scan::ntfs::compact::Base::from_record(&directory_entry, &directory_evidence)
                .observation(&accounting, directory_object.volume);
        for observed in [direct, compact] {
            assert_eq!(observed.kind, EntryKind::Directory);
            assert_eq!(observed.bytes.apparent, Bytes::Unknown);
            assert_eq!(observed.bytes.allocated, Bytes::Unknown);
        }
        assert_eq!(native_accounting.root().coverage, Coverage::Complete);
        assert!(native_accounting.issues().is_empty());
        let mft_accounting =
            scan_verified(&accounting, None, 2, |_| ControlFlow::Continue(()), None)
                .unwrap()
                .snapshot;
        let mft_fields = fields(&mft_accounting);
        let native_fields = fields(&native_accounting);
        assert_eq!(
            mft_fields.keys().collect::<Vec<_>>(),
            native_fields.keys().collect::<Vec<_>>()
        );
        for (path, (kind, object, apparent)) in &mft_fields {
            let (native_kind, native_object, native_apparent) = native_fields.get(path).unwrap();
            assert_eq!((kind, object), (native_kind, native_object), "{path:?}");
            match apparent {
                Bytes::Known(value) => {
                    assert_eq!(*native_apparent, Bytes::Known(*value), "{path:?}")
                }
                Bytes::Partial(value) => assert!(
                    matches!(native_apparent, Bytes::Known(total) if value <= total),
                    "{path:?}"
                ),
                Bytes::Unknown => {}
            }
        }
        let linked_path = many_links.join("original.txt");
        let Bytes::Known(native_link_bytes) = native_fields[&linked_path].2 else {
            panic!("native hard-link fixture size is unavailable");
        };
        assert!(native_link_bytes > 0);
        match mft_fields[&linked_path].2 {
            Bytes::Known(value) => assert_eq!(value, native_link_bytes),
            Bytes::Partial(value) => assert!(value <= native_link_bytes),
            // The current metadata evidence cannot prove this file's data
            // completeness; do not manufacture a known size.
            Bytes::Unknown => {}
        }
        assert_eq!(mft_accounting.root().coverage, Coverage::Partial);
        assert!(
            mft_accounting
                .issues()
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        for name in ["sparse.bin", "compressed.bin", "streams.txt"] {
            let path = accounting.join(name);
            let native = native_accounting
                .entries()
                .find(|entry| entry.path == path)
                .unwrap();
            let mft = mft_accounting
                .entries()
                .find(|entry| entry.path == path)
                .unwrap();
            let Bytes::Known(native_bytes) = native.observed_bytes.allocated else {
                panic!("native allocation is unavailable for {name}");
            };
            if name != "streams.txt" {
                let Bytes::Known(apparent) = native.observed_bytes.apparent else {
                    panic!("native apparent size is unavailable for {name}");
                };
                assert!(
                    native_bytes < apparent,
                    "{name} fixture is not space-saving"
                );
                assert_eq!(
                    mft.observed_bytes.allocated,
                    Bytes::Known(native_bytes),
                    "{name}"
                );
            } else {
                match mft.observed_bytes.allocated {
                    Bytes::Known(mft_bytes) => assert_eq!(mft_bytes, native_bytes, "{name}"),
                    Bytes::Partial(mft_bytes) => assert!(mft_bytes <= native_bytes, "{name}"),
                    Bytes::Unknown => panic!("MFT allocation is unavailable for {name}"),
                }
            }
        }
        for (name, expected_size) in [
            ("sparse.bin", 4 * 1024 * 1024),
            ("compressed.bin", 128 * 1024),
            ("streams.txt", 7),
        ] {
            let entry = mft_accounting
                .entries()
                .find(|entry| entry.path == accounting.join(name))
                .unwrap();
            assert_eq!(
                entry.observed_bytes.apparent,
                Bytes::Known(expected_size),
                "{name}"
            );
        }
        assert_eq!(mft_accounting.root().coverage, Coverage::Partial);
        let accounting_stage = tempfile::tempdir().unwrap();
        let staged_accounting =
            staged::scan_staged_verified(&accounting, 2, accounting_stage.path(), |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        let mut staged_accounting_fields = std::collections::BTreeMap::new();
        staged_accounting
            .stage
            .visit_nodes(|node| {
                if node.entry.kind == EntryKind::Directory {
                    assert_eq!(node.entry.coverage, Coverage::Partial);
                    assert!(node.retain_missing);
                }
                staged_accounting_fields.insert(
                    node.entry.path,
                    (
                        node.entry.kind,
                        node.entry.object,
                        node.entry.observed_bytes,
                    ),
                );
                Ok(())
            })
            .unwrap();
        let mft_accounting_fields = mft_accounting
            .entries()
            .map(|entry| {
                (
                    entry.path.clone(),
                    (entry.kind, entry.object, entry.observed_bytes),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(staged_accounting_fields, mft_accounting_fields);
        for (path, expected) in &mft_accounting_fields {
            let entry = full
                .snapshot
                .entries()
                .find(|entry| entry.path == *path)
                .unwrap();
            assert_eq!((entry.kind, entry.object), (expected.0, expected.1));
            if path == &accounting {
                // The scoped root is observed through a native handle. The
                // whole-volume record has no validated directory-index size.
                assert!(matches!(expected.2.apparent, Bytes::Known(_)));
                assert_eq!(entry.observed_bytes.apparent, Bytes::Unknown);
                assert_eq!(entry.observed_bytes.allocated, Bytes::Unknown);
            } else {
                assert_eq!(entry.observed_bytes, expected.2, "{}", path.display());
            }
        }
        let volume_stage = tempfile::tempdir().unwrap();
        let staged_volume =
            staged::scan_staged_verified(volume_root, 2, volume_stage.path(), |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        let mut staged_directory = None;
        staged_volume
            .stage
            .visit_nodes(|node| {
                if node.entry.path == accounting {
                    staged_directory = Some(node.entry.observed_bytes);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            staged_directory.unwrap(),
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            }
        );
        assert!(
            staged_accounting
                .issues
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );

        // Request cancellation after a real expensive verification has begun.
        // Each collector must notice it at its next expensive-record poll,
        // even when the normal 4096-record progress interval is not reached.
        for collector in 0..3 {
            let inspected = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let stopped_at = std::cell::Cell::new(None);
            let hook_inspected = inspected.clone();
            let raw = first_volume.raw_mft().unwrap();
            let serial = raw.volume_serial();
            let pinned = first_volume.pinned_source().unwrap();
            let open = || pinned.open().map_err(io::Error::other);
            let result = ntfs::with_test_batch_inspection(
                move |_| {
                    hook_inspected.set(hook_inspected.get() + 1);
                    Ok(())
                },
                || {
                    let mut progress = |processed, _| {
                        if inspected.get() > 0 {
                            stopped_at.set(Some(processed));
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    };
                    match collector {
                        0 => crate::scan::ntfs::bulk::collect(
                            &first_volume,
                            &raw,
                            serial,
                            &mut progress,
                        )
                        .map(|_| ()),
                        1 => crate::scan::ntfs::compact::collect(
                            &first_volume,
                            &raw,
                            serial,
                            &mut progress,
                        )
                        .map(|_| ()),
                        _ => crate::scan::ntfs::compact::collect_parallel(
                            &raw,
                            serial,
                            2,
                            &open,
                            &mut progress,
                        )
                        .map(|_| ()),
                    }
                },
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(inspected.get(), 16, "collector {collector}");
            assert_ne!(stopped_at.get().unwrap() % 4096, 0, "collector {collector}");
        }

        // Inject a mismatched sparse record into the actual collectors before
        // their verification read. Live MFT scans return partial evidence
        // instead of aborting: both hard-link aliases report unknown sizes,
        // the scan records incomplete evidence, and missing entries are
        // retained as stale rather than committed as deletions.
        const INCOMPLETE_EVIDENCE_ISSUE: &str =
            "NTFS MFT records changed or could not be inspected completely";
        let sparse_path = accounting.join("sparse.bin");
        let sparse_alias = accounting.join("sparse-alias.bin");
        let sparse_object = native::observe(&sparse_path).unwrap().0.object.unwrap();
        assert_eq!(
            native::observe(&sparse_alias).unwrap().0.object,
            Some(sparse_object)
        );
        let reference = u64::try_from(sparse_object.file).unwrap();
        let index_dir = tempfile::tempdir().unwrap();
        let index = crate::index::Index::open(index_dir.path().join("index.sqlite")).unwrap();
        let baseline = index
            .prepare_scan_mode(&accounting, None, 2, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[baseline]).unwrap().unwrap();
        let retained_missing = accounting.join("previously-indexed-missing.txt");
        let expected_rev = index.read().unwrap().root_revision(&accounting).unwrap();
        index
            .commit(&[crate::index::Update::changes(
                accounting.clone(),
                expected_rev,
                vec![crate::index::Change::Put {
                    observation: Observation {
                        path: retained_missing.clone(),
                        kind: EntryKind::File,
                        object: None,
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(11),
                            allocated: Bytes::Known(16),
                        },
                        observed_at: SystemTime::now(),
                        modified_at: None,
                        created_at: None,
                    },
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap()
            .unwrap();
        let previous_accounting = index
            .read()
            .unwrap()
            .snapshot(&accounting)
            .unwrap()
            .unwrap();
        assert!(
            previous_accounting
                .entries()
                .any(|entry| entry.path == retained_missing)
        );

        // Foreground/in-memory MFT scan safety contract.
        {
            let called = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_called = called.clone();
            let mut observed = Vec::new();
            let mut finished = false;
            let tree = ntfs::with_test_batch_inspection(
                move |entry| {
                    if entry.file_reference.get() == reference && !hook_called.replace(true) {
                        entry.real_size = entry.real_size.checked_add(1).unwrap();
                    }
                    Ok(())
                },
                || {
                    scan_verified(
                        &accounting,
                        Some(&previous_accounting),
                        2,
                        |event| {
                            match event {
                                ScanEvent::Observed(value) => observed.push(value.path.clone()),
                                ScanEvent::TraversalFinished => finished = true,
                                _ => {}
                            }
                            ControlFlow::Continue(())
                        },
                        None,
                    )
                },
            )
            .expect("changed sparse record should return incomplete scan evidence");
            assert!(called.get(), "the mutation hook was not reached");
            assert!(finished);
            assert!(observed.contains(&sparse_path));
            assert!(observed.contains(&sparse_alias));
            assert!(!observed.contains(&retained_missing));
            assert_eq!(tree.snapshot.root().coverage, Coverage::Partial);
            assert!(
                tree.snapshot
                    .issues()
                    .iter()
                    .any(|issue| issue.message == INCOMPLETE_EVIDENCE_ISSUE)
            );
            assert!(
                tree.snapshot
                    .issues()
                    .iter()
                    .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
            );
            for path in [&sparse_path, &sparse_alias] {
                let entry = tree
                    .snapshot
                    .entries()
                    .find(|entry| entry.path == *path)
                    .unwrap();
                assert_eq!(entry.object, Some(sparse_object), "{path:?}");
                assert_eq!(entry.observed_bytes.apparent, Bytes::Unknown, "{path:?}");
                assert_eq!(entry.observed_bytes.allocated, Bytes::Unknown, "{path:?}");
                assert_eq!(entry.modified_at, None, "{path:?}");
                assert_eq!(entry.created_at, None, "{path:?}");
            }
            let retained = tree
                .snapshot
                .entries()
                .find(|entry| entry.path == retained_missing)
                .expect("missing entry must be retained rather than deleted");
            assert!(retained.stale);
            assert_eq!(retained.coverage, Coverage::Unobserved);
        }

        // Staged/index-commit MFT scan safety contract.
        {
            let called = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_called = called.clone();
            let staging = tempfile::tempdir().unwrap();
            let mut observed = Vec::new();
            let mut finished = false;
            let staged_scan = ntfs::with_test_batch_inspection(
                move |entry| {
                    if entry.file_reference.get() == reference && !hook_called.replace(true) {
                        entry.real_size = entry.real_size.checked_add(1).unwrap();
                    }
                    Ok(())
                },
                || {
                    staged::scan_staged_verified(&accounting, 2, staging.path(), |event| {
                        match event {
                            ScanEvent::Observed(value) => observed.push(value.path.clone()),
                            ScanEvent::TraversalFinished => finished = true,
                            _ => {}
                        }
                        ControlFlow::Continue(())
                    })
                },
            )
            .expect("changed sparse record should return incomplete staged evidence");
            assert!(called.get(), "the mutation hook was not reached");
            assert!(finished);
            assert!(observed.contains(&sparse_path));
            assert!(observed.contains(&sparse_alias));
            assert!(!observed.contains(&retained_missing));
            assert!(
                staged_scan
                    .issues
                    .iter()
                    .any(|issue| issue.message == INCOMPLETE_EVIDENCE_ISSUE)
            );
            assert!(
                staged_scan
                    .issues
                    .iter()
                    .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
            );
            let mut sparse_seen = std::collections::BTreeMap::new();
            staged_scan
                .stage
                .visit_nodes(|node| {
                    if node.entry.kind == EntryKind::Directory {
                        assert_eq!(node.entry.coverage, Coverage::Partial);
                        assert!(node.retain_missing);
                    }
                    if node.entry.path == sparse_path || node.entry.path == sparse_alias {
                        sparse_seen.insert(
                            node.entry.path.clone(),
                            (
                                node.entry.object,
                                node.entry.observed_bytes,
                                node.entry.modified_at,
                                node.entry.created_at,
                            ),
                        );
                    }
                    Ok(())
                })
                .unwrap();
            for path in [&sparse_path, &sparse_alias] {
                let (object, bytes, modified_at, created_at) = sparse_seen.get(path).unwrap();
                assert_eq!(*object, Some(sparse_object), "{path:?}");
                assert_eq!(bytes.apparent, Bytes::Unknown, "{path:?}");
                assert_eq!(bytes.allocated, Bytes::Unknown, "{path:?}");
                assert_eq!(*modified_at, None, "{path:?}");
                assert_eq!(*created_at, None, "{path:?}");
            }
            let update = index
                .prepare_private_staged_root(&accounting, staged_scan, || false)
                .unwrap();
            index.commit(&[update]).unwrap().unwrap();
            let read = index.read().unwrap();
            let retained = read
                .by_path(&accounting, &retained_missing)
                .unwrap()
                .expect("staged partial scan must not commit missing entry as deletion");
            assert!(retained.entry.stale);
            assert_eq!(retained.entry.coverage, Coverage::Unobserved);
            for path in [&sparse_path, &sparse_alias] {
                let committed = read
                    .by_path(&accounting, path)
                    .unwrap()
                    .expect("sparse alias must be committed with unknown sizes");
                assert_eq!(
                    committed.entry.observed_bytes.apparent,
                    Bytes::Unknown,
                    "{path:?}"
                );
                assert_eq!(
                    committed.entry.observed_bytes.allocated,
                    Bytes::Unknown,
                    "{path:?}"
                );
            }
        }

        // Integration probe: a normal filesystem write may not be visible
        // immediately to a raw MFT reader, even after a flush. Treat lack of
        // visibility as a failed probe rather than proof of no change.
        let raw_mft = first_volume.raw_mft().unwrap();
        let options = ntfs_mft::MftStreamOptions::new(raw_mft.file_record_size())
            .unwrap()
            .resolve_extensions(true);
        let mut stream =
            ntfs_mft::MftStream::from_reader(raw_mft.byte_reader().unwrap(), options).unwrap();
        let old = stream
            .read_record(reference & 0x0000_ffff_ffff_ffff)
            .unwrap();
        assert_eq!(old.entry.file_reference.get(), reference);
        assert!(old.entry.is_sparse);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&sparse_alias)
            .unwrap();
        file.set_len(4 * 1024 * 1024 + 1).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            native::observe(&sparse_path).unwrap().0.bytes.apparent,
            Bytes::Known(4 * 1024 * 1024 + 1)
        );
        let direct_result =
            ntfs::MftInspector::new(&raw_mft).map(|mut inspector| inspector.inspect(&old.entry));
        let mut inspector = None;
        let verified_result =
            ntfs::batched_evidence(&raw_mft, &old.entry, old.metadata, &mut inspector);
        // Probe a new file object opened from the retained volume handle,
        // before any path-based reopen can affect volume visibility.
        let handle_reopen_result = (|| -> io::Result<_> {
            let reopened = first_volume.reopen_object().map_err(io::Error::other)?;
            verify_windows_root_volume(&reopened, &first_root, first_object)?;
            let reopened_mft = reopened.raw_mft().map_err(io::Error::other)?;
            Ok(ntfs::MftInspector::new(&reopened_mft)?.inspect(&old.entry))
        })();
        let retained_after_handle_reopen =
            ntfs::MftInspector::new(&raw_mft).map(|mut inspector| inspector.inspect(&old.entry));
        // Diagnose whether an independently opened, identity-checked volume
        // sees a newer record than the retained source. This is a fixture
        // probe only; production readers remain pinned to their original handle.
        let reopened = volume_for(&sparse_alias).unwrap();
        verify_windows_root_volume(&reopened, &first_root, first_object).unwrap();
        let reopened_mft = reopened.raw_mft().unwrap();
        let reopened_result =
            ntfs::batched_evidence(&reopened_mft, &old.entry, old.metadata, &mut None);
        let retained_after_reopen =
            ntfs::MftInspector::new(&raw_mft).map(|mut inspector| inspector.inspect(&old.entry));
        eprintln!(
            "direct retained MFT: {direct_result:?}; same-object verification: {verified_result:?}; handle reopen: {handle_reopen_result:?}; retained after handle reopen: {retained_after_handle_reopen:?}; path reopen: {reopened_result:?}; retained after path reopen: {retained_after_reopen:?}"
        );
        // Run this experiment after the raw-reader probes so the control code
        // cannot alter their setup.
        let control_before =
            fixture_ntfs_record(&first_volume, reference, raw_mft.file_record_size());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&sparse_alias)
            .unwrap();
        file.set_len(4 * 1024 * 1024 + 2).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let control_after =
            fixture_ntfs_record(&first_volume, reference, raw_mft.file_record_size());
        let control_changed = match (&control_before, &control_after) {
            (Ok(before), Ok(after)) => Ok(before != after),
            (Err(error), _) | (_, Err(error)) => Err(error.to_string()),
        };
        eprintln!("filesystem control record changed: {control_changed:?}");
        let verified_evidence = verified_result
            .expect("same-object verification should return incomplete evidence, not abort");
        assert!(
            verified_evidence.changed_or_unreadable,
            "same-object verification did not expose the flushed file change"
        );
        assert_eq!(verified_evidence.physical_allocation, None);
        let reopened_evidence = reopened_result
            .expect("reopened MFT verification should return incomplete evidence, not abort");
        assert!(
            reopened_evidence.changed_or_unreadable,
            "reopened MFT did not expose the flushed file change"
        );
        assert_eq!(reopened_evidence.physical_allocation, None);

        // Ordinary records do not currently receive this verification in the
        // batched collectors. Probe whether one newly opened volume object can
        // observe a flushed ordinary-file change before designing a bounded
        // second pass; this does not establish live snapshot continuity.
        let ordinary = first_path.join("file.txt");
        let ordinary_object = native::observe(&ordinary).unwrap().0.object.unwrap();
        let ordinary_reference = u64::try_from(ordinary_object.file).unwrap();
        let before = stream
            .read_record(ordinary_reference & 0x0000_ffff_ffff_ffff)
            .unwrap();
        assert_eq!(before.entry.file_reference.get(), ordinary_reference);
        assert!(!before.entry.is_sparse && !before.entry.is_compressed);
        assert_eq!(
            native::observe(&ordinary).unwrap().0.bytes.apparent,
            Bytes::Known(before.entry.real_size)
        );
        let new_length = before.entry.real_size.checked_add(37).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&ordinary)
            .unwrap();
        file.set_len(new_length).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            native::observe(&ordinary).unwrap().0.bytes.apparent,
            Bytes::Known(new_length)
        );
        let reopened = first_volume.reopen_object().unwrap();
        verify_windows_root_volume(&reopened, &first_root, first_object).unwrap();
        let fresh = reopened.raw_mft().unwrap();
        let mut inspector = ntfs::MftInspector::new(&fresh).unwrap();
        let current = inspector
            .read_reference(&fresh, ordinary_reference)
            .unwrap();
        assert_eq!(current.file_reference.get(), ordinary_reference);
        assert_eq!(current.real_size, new_length);
        let evidence = inspector.inspect(&before.entry);
        assert!(
            evidence.changed_or_unreadable,
            "reopened volume did not detect the ordinary-file change"
        );
        let old_evidence = ntfs::MftEvidence {
            metadata: Some(before.metadata),
            changed_or_unreadable: false,
            physical_allocation: None,
        };
        let error = ntfs::verify_fresh_bulk_records(
            &raw_mft,
            std::slice::from_ref(&before.entry),
            std::slice::from_ref(&old_evidence),
            || ControlFlow::Continue(()),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed during fresh verification"),
            "{error}"
        );
        let current_evidence = inspector.inspect(&current);
        assert!(!current_evidence.changed_or_unreadable);
        ntfs::verify_fresh_bulk_records(
            &fresh,
            std::slice::from_ref(&current),
            std::slice::from_ref(&current_evidence),
            || ControlFlow::Continue(()),
        )
        .unwrap();
        let incomplete = ntfs::MftEvidence {
            metadata: current_evidence.metadata,
            changed_or_unreadable: true,
            physical_allocation: None,
        };
        assert!(
            ntfs::verify_fresh_bulk_records(
                &fresh,
                std::slice::from_ref(&current),
                std::slice::from_ref(&incomplete),
                || ControlFlow::Continue(()),
            )
            .unwrap_err()
            .to_string()
            .contains("already incomplete")
        );
        assert_eq!(
            ntfs::verify_fresh_bulk_records(&fresh, &[], &[], || ControlFlow::Break(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted,
        );
        let many_records = vec![current.clone(); 129];
        let many_evidence: Vec<_> = (0..many_records.len())
            .map(|_| ntfs::MftEvidence {
                metadata: current_evidence.metadata,
                changed_or_unreadable: false,
                physical_allocation: None,
            })
            .collect();
        let calls = std::cell::Cell::new(0);
        let cancelled =
            ntfs::verify_fresh_bulk_records(&fresh, &many_records, &many_evidence, || {
                calls.set(calls.get() + 1);
                if calls.get() == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap_err();
        assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with an NTFS image"]
    fn scoped_index_reader_stays_pinned_after_source_path_replacement() {
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("volume.img");
        std::fs::copy(image, &path).unwrap();
        let volume = Volume::from_fixture_image(&path).unwrap();
        let source = volume.pinned_source().unwrap();
        let mft = volume.raw_mft().unwrap();
        let expected = mft.read_record(5).unwrap().unwrap().file_reference.get();
        std::fs::rename(&path, temp.path().join("original.img")).unwrap();
        std::fs::write(&path, [0u8; 512]).unwrap();

        for candidate in [&volume, &source.open().unwrap()] {
            let raw = candidate.raw_mft().unwrap();
            let reader = raw
                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .unwrap();
            let mut index = crate::scan::ntfs::index::DirectoryIndex::new(reader).unwrap();
            assert_eq!(index.volume_serial(), mft.volume_serial());
            assert_eq!(index.root_reference().unwrap(), expected);
        }
    }

    #[test]
    fn windows_root_identity_requires_volume_reference_and_native_match() {
        let expected = ObjectId {
            volume: 42,
            file: u128::from((7_u64 << 48) | 33),
        };
        let reference = expected.file as u64;
        assert!(
            verify_windows_root_identity(expected, reference, reference, 42, Some(expected))
                .is_ok()
        );
        assert!(
            verify_windows_root_identity(expected, reference, reference, 43, Some(expected))
                .is_err()
        );
        assert!(
            verify_windows_root_identity(
                expected,
                reference,
                reference ^ (1 << 48),
                42,
                Some(expected)
            )
            .is_err()
        );
        assert!(verify_windows_root_identity(expected, reference, reference, 42, None).is_err());
        let mut replacement = expected;
        replacement.file ^= 1;
        assert!(
            verify_windows_root_identity(expected, reference, reference, 42, Some(replacement))
                .is_err()
        );
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and elevated raw-volume access"]
    fn pinned_windows_workers_reject_root_and_volume_mismatches() {
        let root = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let mut source = PinnedScopedIndex::open(&root).unwrap();
        let expected = source.reference;
        let first = source.open_index_with_flow(&()).unwrap();
        let second = source.open_index_with_flow(&()).unwrap();
        assert_eq!(first.volume_serial(), source.object.volume);
        assert_eq!(second.volume_serial(), source.object.volume);
        source.reference ^= 1 << 48;
        assert!(source.open_index_with_flow(&()).is_err());
        source.reference = expected;
        source.object.volume = source.object.volume.wrapping_add(1);
        assert!(source.open_index_with_flow(&()).is_err());
    }

    #[test]
    fn resident_lower_bound_agrees_with_windows_allocation_units() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(fixture.path(), [0u8; 9]).unwrap();
        let native = native::observe(fixture.path()).unwrap().0;
        assert_eq!(native.bytes.allocated, Bytes::Known(16));
        assert_eq!(resident_allocation(9), Bytes::Partial(16));
        assert_eq!(resident_allocation(u64::MAX), Bytes::Unknown);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod scoped_identity_tests {
    use super::*;
    use std::{io::BufReader, os::unix::fs::MetadataExt};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn pinned_scoped_workers_verify_the_full_root_reference() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let mut source = PinnedScopedIndex::open(&mount.join("sample")).unwrap();
        let expected = source.root_reference();
        let mut first = source.open_index().unwrap();
        let mut second = source.open_index().unwrap();
        assert_eq!(
            first.root_reference().unwrap(),
            second.root_reference().unwrap()
        );
        assert_ne!(expected, 0);
        source.reference ^= 1 << 48;
        assert!(source.open_index().is_err());
        source.reference = expected;
        source.object.volume = source.object.volume.wrapping_add(1);
        assert!(source.open_index().is_err());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn scoped_worker_charges_ancestor_entries_and_honors_cancellation() {
        use std::cell::Cell;
        struct Budget {
            credits: Cell<usize>,
            inspected: Cell<usize>,
            limit: usize,
        }
        impl RootVerificationFlow for Budget {
            fn cancelled(&self) -> bool {
                false
            }
            fn credit(&self) -> io::Result<()> {
                let count = self.credits.get();
                if count == self.limit {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                self.credits.set(count + 1);
                Ok(())
            }
            fn inspected(&self, _child: bool) -> io::Result<()> {
                self.inspected.set(self.inspected.get() + 1);
                Ok(())
            }
        }
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let initial = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 1,
        };
        assert_eq!(
            PinnedScopedIndex::open_with_flow(&mount.join("sample"), &initial)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(initial.credits.get(), 1);
        assert_eq!(initial.inspected.get(), 1);
        let source = PinnedScopedIndex::open(&mount.join("sample")).unwrap();
        let limited = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 1,
        };
        assert_eq!(
            source.open_index_with_flow(&limited).err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(limited.credits.get(), 1);
        assert_eq!(limited.inspected.get(), 1);
        let complete = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 10_000,
        };
        source.open_index_with_flow(&complete).unwrap();
        assert!(complete.inspected.get() > 1);
        assert_eq!(complete.credits.get(), complete.inspected.get());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn scoped_provider_preserves_nested_parents() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let (root_observation, issues) = native::observe(&root).unwrap();
        let object = root_observation.object.unwrap();
        let reference = mft
            .read_record(std::fs::metadata(&root).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let reader = crate::scan::ntfs::volume::open(&volume).unwrap();
        let index = crate::scan::ntfs::index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        let tree = scan_scoped(
            index,
            &root,
            reference,
            object,
            root_observation,
            issues,
            None,
            SystemTime::now(),
            2,
            || Volume::from_mount_point(&mount).map_err(io::Error::other),
            || Ok(()),
            &mut |_| ControlFlow::Continue(()),
        )
        .unwrap();
        let find = |path: &Path| {
            tree.snapshot
                .entries()
                .find(|entry| entry.path == path)
                .unwrap()
        };
        let directory = find(&root.join("sub"));
        assert_eq!(directory.parent, Some(tree.snapshot.root().id));
        assert_eq!(
            find(&root.join("hello.txt")).parent,
            Some(tree.snapshot.root().id)
        );
        assert_eq!(
            find(&root.join("sub/hardlink.txt")).parent,
            Some(directory.id)
        );

        let (observation, issues) = native::observe(&root).unwrap();
        let reader = crate::scan::ntfs::volume::open(&volume).unwrap();
        let index = crate::scan::ntfs::index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        let mut observations = 0;
        let mut finished = false;
        let result = scan_scoped(
            index,
            &root,
            reference,
            object,
            observation,
            issues,
            None,
            SystemTime::now(),
            2,
            || Volume::from_mount_point(&mount).map_err(io::Error::other),
            || Err(io::Error::other("injected final root validation failure")),
            &mut |event| {
                match event {
                    ScanEvent::Observed(_) => observations += 1,
                    ScanEvent::TraversalFinished => finished = true,
                    _ => {}
                }
                ControlFlow::Continue(())
            },
        );
        assert!(result.is_err());
        assert!(observations > 0);
        assert!(!finished);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn rejects_scoped_root_identity_or_sequence_mismatch() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let metadata = std::fs::metadata(&root).unwrap();
        let object = ObjectId {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        };
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(metadata.ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let reader = crate::scan::ntfs::volume::open(&volume).unwrap();
        let mut index =
            crate::scan::ntfs::index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        verify_scoped_root(&mut index, &root, &mount, reference, object, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(
            verify_scoped_root(
                &mut index,
                &root,
                &mount,
                reference ^ (1 << 48),
                object,
                || ControlFlow::Continue(())
            )
            .is_err()
        );
        let wrong_volume = ObjectId {
            volume: object.volume.wrapping_add(1),
            ..object
        };
        assert!(
            verify_scoped_root(&mut index, &root, &mount, reference, wrong_volume, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }
}

#[cfg(test)]
mod partial_coverage_tests {
    use super::super::*;
    use std::path::PathBuf;

    fn sample_observation(
        path: PathBuf,
        kind: EntryKind,
        size: u64,
        now: SystemTime,
    ) -> Observation {
        Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: if kind == EntryKind::File {
                ByteSizes {
                    apparent: Bytes::Known(size),
                    allocated: Bytes::Known(size),
                }
            } else {
                ZERO
            },
            observed_at: now,
            modified_at: Some(now),
            created_at: Some(now),
        }
    }

    #[test]
    fn unfenced_ntfs_scan_marks_directories_partial_and_records_journal_continuity_issue() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let root = PathBuf::from("/fixture");
        let sub = root.join("sub");
        let file = sub.join("one.txt");

        for incomplete_evidence in [false, true] {
            let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
            let mut scan = Scan::new(&mut on_event);
            let root_pos = scan.nodes.len();
            scan.add(
                None,
                sample_observation(root.clone(), EntryKind::Directory, 0, now),
                Vec::new(),
            );
            let sub_pos = scan.nodes.len();
            scan.add(
                Some(root_pos),
                sample_observation(sub.clone(), EntryKind::Directory, 0, now),
                Vec::new(),
            );
            let file_pos = scan.nodes.len();
            scan.add(
                Some(sub_pos),
                sample_observation(file.clone(), EntryKind::File, 5, now),
                Vec::new(),
            );

            mark_unfenced_ntfs_partial(&mut scan, &root, incomplete_evidence);

            assert_eq!(scan.nodes[root_pos].entry.coverage, Coverage::Partial);
            assert!(scan.nodes[root_pos].retain_missing);
            assert_eq!(scan.nodes[sub_pos].entry.coverage, Coverage::Partial);
            assert!(scan.nodes[sub_pos].retain_missing);
            assert_eq!(scan.nodes[file_pos].entry.coverage, Coverage::Complete);
            assert!(!scan.nodes[file_pos].retain_missing);

            let tree = scan.finish(None, now).unwrap();
            assert_eq!(tree.snapshot.root().coverage, Coverage::Partial);
            assert_eq!(
                tree.snapshot.root().subtree_bytes.apparent,
                Bytes::Partial(5)
            );
            let sub_entry = tree
                .snapshot
                .entries()
                .find(|entry| entry.path == sub)
                .unwrap();
            assert_eq!(sub_entry.coverage, Coverage::Partial);
            assert_eq!(sub_entry.subtree_bytes.apparent, Bytes::Partial(5));

            let issues = tree.snapshot.issues();
            assert!(issues.iter().any(|issue| {
                issue.path == root
                    && issue.kind == io::ErrorKind::Unsupported
                    && issue.message == UNFENCED_NTFS_ISSUE
            }));
            assert_eq!(
                issues.iter().any(|issue| {
                    issue.path == root
                        && issue.message
                            == "NTFS MFT records changed or could not be inspected completely"
                }),
                incomplete_evidence
            );
        }
    }
}
