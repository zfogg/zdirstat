# Volume and disk image inspection

```sh
zdirstat --volumes
zdirstat --volumes --disk-image /path/to/vm.qcow2
zdirstat --tui --volumes --disk-image /path/to/disk.raw
```

Repeat `--disk-image PATH` to add backing files to the local inventory. The interactive view supports Up and Down, Page Up and Page Down, Home and End, and Q or Esc to exit. Use `--glyphs ascii` for ASCII-safe paths and `--color never` to disable TUI color. Both views show partial results when a provider or an image cannot be inspected.

The report shows three independent measurements.

- **Filesystem capacity, free and available** come from the mounted filesystem. Available bytes account for filesystem reservations or caller limits when the provider reports them. A guest free figure appears only when the OS associates a mount with a specific backing image.
- **Image logical capacity** is the virtual space advertised by the image or loop device. It can be larger or smaller than the host file’s allocation. **Host allocated** comes from the host filesystem and measures charged file blocks. A sparse bundle includes blocks charged to its local bundle tree. These observations can overlap across mount aliases, shared storage pools, hard links, or shared extents. Treat each row as its own observation.
- **Host reclaim estimate** is a measured upper bound when evidence supports one. On Linux, an explicitly inspected raw file can report allocated, unshared unwritten extents from FIEMAP when the kernel reports a complete extent map and file identity and metadata agree across the query. An extent upper bound does not predict available space on the underlying storage pool. Guest free space and sparse holes never supply this estimate.

## Providers

| Host    | Mounts and discovered images                                                                                                                      | Image evidence                                                                                                                                                                                                            |
| ------- | ------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Linux   | Current mount namespace and readable loop backing paths. Recognizes standard Docker Desktop backing paths.                                        | Loop capacity, active attachment, mounted guest partitions, and discard capability. FIEMAP on supported filesystems and architectures can report a raw-image reclaim upper bound.                                         |
| macOS   | Native mount table and Apple Disk Images attachments. Recognizes standard Docker Desktop backing paths.                                           | Apple’s `hdiutil` reports sparse images and sparse bundles, virtual capacity, and mount associations. Standalone Apple disk image input accepts `.dmg`, `.sparseimage`, and `.sparsebundle`.                              |
| Windows | Local drive letters and volume directory mounts, mapped drive letters, current-user WSL registrations, and standard Docker Desktop backing paths. | Microsoft Virtual Disk reports VHD and VHDX capacity, disk type and loaded state when readable. WSL’s running distribution list adds positive activity evidence. Locked disks may only expose allocation or WSL activity. |

Explicit `.qcow2` images use QCOW2 header evidence across platforms. The reader inspects the local container header and does not open parents or external data files. QCOW2 backing chains, snapshots, encryption and unrecognized features require provider review. Explicit `.raw` or `.img` filenames identify raw disk byte streams. Use an explicit path for a relocated Docker or VM backing file. Its owning service is unknown unless a provider identifies it. Remote Docker context inventory belongs to the Docker object provider.

Active means the provider observed an attachment. Unknown activity includes cases where a VM, service, or other process can hold the image outside the observed attachment inventory. Detached is scoped to the reporting provider and describes the observation time. Mounted filesystem records and image records are sampled independently. Reopen the view to refresh.

On macOS a mount refresh that stalls falls back to the cached mount table and labels the usage as cached.
On Linux and Windows, mount rows remain visible with unknown usage when a capacity query stalls. Usage queries share a one-second deadline, with known local volumes probed first.

## Action boundary

Inspection reads mount tables, file metadata, and provider observations. It holds no cleanup selection or permission to act. A compaction candidate is evidence for review by the owning storage provider. Compaction would require identifying and revalidating the image, its owner, activity, parent and snapshot dependencies, applicable guest filesystem, and supported operation at the time of execution.

Deleting a guest file changes the guest filesystem’s free space. The host only recovers blocks when the storage stack releases them. Deleting the backing image removes the entire stored virtual disk and has separate consequences for an attached or dependent workload. This view has only inspection and navigation actions.

[Microsoft Virtual Disk information](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/ns-virtdisk-get_virtual_disk_info) · [Apple Disk Images manual](https://man.freebsd.org/cgi/man.cgi?apropos=0&manpath=macOS+26.7&query=hdiutil&sektion=1) · [QCOW2 format](https://www.qemu.org/docs/master/interop/qcow2.html) · [Docker Desktop backing files](https://docs.docker.com/desktop/settings-and-maintenance/backup-and-restore/)
