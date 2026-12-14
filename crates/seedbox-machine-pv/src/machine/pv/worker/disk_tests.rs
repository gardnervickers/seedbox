use super::*;

/// A store with a durable write and three unflushed ones, one of them zero.
fn ended() -> Store {
    let mut store = Store::zeroed(8).unwrap();
    store.write(1, &[1; 512]).unwrap();
    store.flush();
    for (sector, value) in [(2, 2), (5, 5), (6, 0)] {
        store.write(sector, &[value; 512]).unwrap();
    }
    store
}

fn boot_disk(directory: &std::path::Path, loss: Option<protocol::DiskLoss>) -> BootDisk {
    let path = directory.join("export");
    let mut file = std::fs::File::create(&path).unwrap();
    ended().write_overlays(&mut file).unwrap();
    BootDisk {
        sectors: 8,
        base: None,
        overlay: Some(path),
        loss,
    }
}

#[test]
fn the_next_worker_keeps_exactly_the_survivors_the_client_chose() {
    let directory = tempfile::tempdir().unwrap();
    let loss = protocol::DiskLoss {
        survivors: vec![5, 6],
        lost: 1,
    };
    let (store, base) = open_disk(&boot_disk(directory.path(), Some(loss))).unwrap();
    let (expected, lost) = ended().crashed_keeping(|sector, _| sector == 5 || sector == 6);
    assert_eq!(lost, 1);
    assert_eq!(store.encode_overlays(), expected.encode_overlays());
    assert_eq!(
        base.encode_overlays(),
        Store::zeroed(8).unwrap().encode_overlays()
    );
}

#[test]
fn a_different_loss_is_not_the_ended_boots_disk() {
    let directory = tempfile::tempdir().unwrap();
    let loss = protocol::DiskLoss {
        survivors: vec![5],
        lost: 1,
    };
    let Err(error) = open_disk(&boot_disk(directory.path(), Some(loss))) else {
        panic!("a different loss opened");
    };
    assert!(
        error.to_string().contains("differs from the ended boot"),
        "{error}"
    );
}

#[test]
fn without_a_loss_the_overlays_are_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _) = open_disk(&boot_disk(directory.path(), None)).unwrap();
    assert_eq!(store.encode_overlays(), ended().encode_overlays());
}
