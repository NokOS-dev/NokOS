use super::*;
use crate::state::{Status, VERSION};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("nok-state-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn state(id: &str) -> ContainerState {
    ContainerState {
        version: VERSION,
        id: id.to_owned(),
        pid: 100,
        start_time: 5,
        created: 1,
        started: None,
        finished: None,
        cgroup: format!("/nok/{id}"),
        status: Status::Created,
        exit: None,
        oom_killed: false,
        vault_keys: Vec::new(),
        log_path: None,
    }
}

#[test]
fn writes_reads_and_removes() {
    let temp = TempDir::new("cycle");
    // The directory is made on the first write.
    let store = Store::new(temp.0.join("containers"));
    assert!(store.read("a").unwrap().is_none());
    store.write(&state("a")).unwrap();
    let mut running = state("a");
    running.status = Status::Running;
    running.started = Some(2);
    store.write(&running).unwrap();
    assert_eq!(store.read("a").unwrap(), Some(running));
    store.remove("a").unwrap();
    store.remove("a").unwrap();
    assert!(store.read("a").unwrap().is_none());
}

#[test]
fn a_missing_directory_holds_nothing() {
    let temp = TempDir::new("missing");
    let loaded = Store::new(temp.0.join("none")).load().unwrap();
    assert!(loaded.states.is_empty() && loaded.broken.is_empty());
}

#[test]
fn load_separates_broken_files_and_drops_temporary_ones() {
    let temp = TempDir::new("load");
    let store = Store::new(&temp.0);
    store.write(&state("b")).unwrap();
    store.write(&state("a")).unwrap();
    fs::write(temp.0.join("broken.json"), b"{").unwrap();
    // Another container's state under this name.
    let moved = fs::read(temp.0.join("a.json")).unwrap();
    fs::write(temp.0.join("renamed.json"), moved).unwrap();
    fs::write(temp.0.join("bad id!.json"), b"{}").unwrap();
    fs::write(temp.0.join(".a.json.tmp.77"), b"half").unwrap();
    fs::write(temp.0.join("notes.txt"), b"not a state").unwrap();

    let loaded = store.load().unwrap();
    let ids: Vec<_> = loaded.states.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    let mut broken: Vec<_> = loaded.broken.iter().map(|b| b.name.as_str()).collect();
    broken.sort_unstable();
    assert_eq!(broken, ["bad id!.json", "broken.json", "renamed.json"]);
    assert!(loaded.has("a") && loaded.has("broken") && !loaded.has("notes"));
    assert!(!temp.0.join(".a.json.tmp.77").exists());
    assert!(temp.0.join("notes.txt").exists());
}

#[test]
fn large_files_are_not_read() {
    let temp = TempDir::new("large");
    let store = Store::new(&temp.0);
    fs::create_dir_all(&temp.0).unwrap();
    fs::write(temp.0.join("big.json"), vec![b' '; MAX_SIZE * 2]).unwrap();
    assert!(matches!(
        store.read("big"),
        Err(StoreError::State(StateError::TooLarge(n))) if n == MAX_SIZE + 1
    ));
}

#[test]
fn ids_cannot_leave_the_directory() {
    let temp = TempDir::new("escape");
    let store = Store::new(&temp.0);
    for id in ["../x", "..", "", "a/b"] {
        assert!(store.read(id).is_err(), "{id}");
        assert!(store.remove(id).is_err(), "{id}");
    }
    let mut bad = state("a");
    bad.id = "../a".to_owned();
    assert!(store.write(&bad).is_err());
}
