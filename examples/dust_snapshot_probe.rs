use std::{ops::ControlFlow, path::PathBuf};

use zdirstat::scan::{DustSnapshotProvider, NativeSnapshotProvider};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let mode = args
        .next()
        .ok_or("expected dust, dust-apparent, or native")?;
    let root = PathBuf::from(args.next().ok_or("expected root path")?);
    let snapshot = if mode == "dust" {
        DustSnapshotProvider
            .dust_try_open(&root)?
            .ok_or("Dust scan required fallback")?
    } else if mode == "dust-apparent" {
        DustSnapshotProvider
            .dust_try_open_apparent(&root)?
            .ok_or("Dust apparent scan required fallback")?
    } else if mode == "native" {
        NativeSnapshotProvider.scan(&root, None, |_| ControlFlow::Continue(()))?
    } else {
        return Err("expected dust, dust-apparent, or native".into());
    };
    println!(
        "{} {:?} {:?}",
        snapshot.entries().len(),
        snapshot.root().subtree_bytes,
        snapshot.root().coverage
    );
    Ok(())
}
