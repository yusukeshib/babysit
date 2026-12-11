//! Kernel notification of entries added to or removed from one directory
//! (kqueue on macOS, inotify on Linux).
//!
//! Both deliver an event synchronously with the change itself, so once a
//! change has completed, the next [`DirWatch::poll`] reports it. That lets a
//! `babysit events` stream skip listing a large sessions directory that did
//! not change, without trusting coarse directory timestamps.

use std::path::Path;

/// What happened to a watched directory since the previous poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirEvent {
    Unchanged,
    /// An entry was added, removed or renamed (or the kernel dropped events).
    Changed,
    /// The directory itself was removed or replaced, or the watch failed:
    /// drop the watch, treat the directory as changed, and watch it anew.
    Lost,
}

/// A watch on one directory's entries.
pub(crate) struct DirWatch(imp::Watch);

impl DirWatch {
    /// Watch `dir`, or `None` if it is missing or the platform cannot watch
    /// it (e.g. Linux's per-user inotify instance limit is reached); callers
    /// then fall back to comparing the directory's stamp.
    pub(crate) fn new(dir: &Path) -> Option<Self> {
        imp::Watch::new(dir).map(Self)
    }

    /// Consume every pending notification without blocking.
    pub(crate) fn poll(&mut self) -> DirEvent {
        self.0.poll()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::DirEvent;
    use nix::libc;
    use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    pub(super) struct Watch {
        queue: Kqueue,
        // Registered with the queue; closing it ends the watch.
        _dir: File,
    }

    const NOW: libc::timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };

    fn gone() -> FilterFlag {
        FilterFlag::NOTE_DELETE | FilterFlag::NOTE_RENAME | FilterFlag::NOTE_REVOKE
    }

    fn blank() -> KEvent {
        KEvent::new(
            0,
            EventFilter::EVFILT_VNODE,
            EventFlag::empty(),
            FilterFlag::empty(),
            0,
            0,
        )
    }

    impl Watch {
        pub(super) fn new(dir: &Path) -> Option<Self> {
            // O_EVTONLY: a descriptor for notifications only, which does not
            // keep the volume from unmounting.
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_EVTONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(dir)
                .ok()?;
            let queue = Kqueue::new().ok()?;
            let register = KEvent::new(
                dir.as_raw_fd() as usize,
                EventFilter::EVFILT_VNODE,
                EventFlag::EV_ADD | EventFlag::EV_CLEAR | EventFlag::EV_RECEIPT,
                FilterFlag::NOTE_WRITE | FilterFlag::NOTE_LINK | gone(),
                0,
                0,
            );
            let mut receipt = [blank()];
            let n = queue.kevent(&[register], &mut receipt, Some(NOW)).ok()?;
            // With EV_RECEIPT every change is answered by an EV_ERROR entry
            // whose data is 0 on success.
            (n == 1 && receipt[0].flags().contains(EventFlag::EV_ERROR) && receipt[0].data() == 0)
                .then_some(Self { queue, _dir: dir })
        }

        pub(super) fn poll(&mut self) -> DirEvent {
            let mut events = [blank(), blank(), blank(), blank()];
            let mut result = DirEvent::Unchanged;
            loop {
                let n = match self.queue.kevent(&[], &mut events, Some(NOW)) {
                    Ok(n) => n,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => return DirEvent::Lost,
                };
                for event in &events[..n] {
                    if event.flags().contains(EventFlag::EV_ERROR)
                        || event.fflags().intersects(gone())
                    {
                        return DirEvent::Lost;
                    }
                    result = DirEvent::Changed;
                }
                if n < events.len() {
                    return result;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::DirEvent;
    use nix::errno::Errno;
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
    use std::path::Path;

    pub(super) struct Watch(Inotify);

    impl Watch {
        pub(super) fn new(dir: &Path) -> Option<Self> {
            let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC).ok()?;
            inotify
                .add_watch(
                    dir,
                    AddWatchFlags::IN_CREATE
                        | AddWatchFlags::IN_DELETE
                        | AddWatchFlags::IN_MOVED_FROM
                        | AddWatchFlags::IN_MOVED_TO
                        | AddWatchFlags::IN_DELETE_SELF
                        | AddWatchFlags::IN_MOVE_SELF
                        | AddWatchFlags::IN_ONLYDIR,
                )
                .ok()?;
            Some(Self(inotify))
        }

        pub(super) fn poll(&mut self) -> DirEvent {
            let gone = AddWatchFlags::IN_DELETE_SELF
                | AddWatchFlags::IN_MOVE_SELF
                | AddWatchFlags::IN_IGNORED
                | AddWatchFlags::IN_UNMOUNT;
            let mut result = DirEvent::Unchanged;
            loop {
                match self.0.read_events() {
                    Ok(events) => {
                        if events.iter().any(|event| event.mask.intersects(gone)) {
                            return DirEvent::Lost;
                        }
                        // Including IN_Q_OVERFLOW: events were dropped.
                        if !events.is_empty() {
                            result = DirEvent::Changed;
                        }
                    }
                    Err(Errno::EAGAIN) => return result,
                    Err(Errno::EINTR) => {}
                    Err(_) => return DirEvent::Lost,
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    use super::DirEvent;
    use std::path::Path;

    pub(super) struct Watch;

    impl Watch {
        pub(super) fn new(_dir: &Path) -> Option<Self> {
            None
        }

        pub(super) fn poll(&mut self) -> DirEvent {
            DirEvent::Lost
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn reports_added_removed_and_replaced_entries_but_not_nested_changes() {
        let root = std::env::temp_dir().join(format!(
            "babysit-watch-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap(),
        ));
        let dir = root.join("sessions");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let mut watch = DirWatch::new(&dir).expect("watch");
        assert_eq!(watch.poll(), DirEvent::Unchanged);

        // A file written inside an entry is not an entry change.
        std::fs::write(dir.join("a/status.json"), "{}").unwrap();
        std::fs::rename(dir.join("a/status.json"), dir.join("a/meta.json")).unwrap();
        assert_eq!(watch.poll(), DirEvent::Unchanged);

        std::fs::create_dir(dir.join("b")).unwrap();
        assert_eq!(watch.poll(), DirEvent::Changed);
        assert_eq!(watch.poll(), DirEvent::Unchanged);
        // Several changes collapse into one report.
        std::fs::remove_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir(dir.join("a")).unwrap();
        assert_eq!(watch.poll(), DirEvent::Changed);
        assert_eq!(watch.poll(), DirEvent::Unchanged);

        // The watched directory itself replaced.
        std::fs::rename(&dir, root.join("old")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(watch.poll(), DirEvent::Lost);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_directory_is_not_watched() {
        assert!(DirWatch::new(Path::new("/nonexistent/babysit/sessions")).is_none());
    }
}
