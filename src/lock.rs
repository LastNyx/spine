//! The guard of a file that Spine locks with `flock`.
//!
//! A lock belongs to the open file, and a child has a copy of every open file
//! between fork and exec. Closing alone would leave the lock to that copy, so
//! it is given back by name.

use std::fs::File;
use std::ops::Deref;

use rustix::fs::{FlockOperation, flock};

/// A file whose lock, if it has one, ends when this is dropped. Taking the
/// lock is left to the user of it; a kill frees it through the kernel.
#[derive(Debug)]
pub struct Locked(File);

impl Locked {
    pub fn new(file: File) -> Locked {
        Locked(file)
    }
}

impl Deref for Locked {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Refused only where there are no locks; closing follows either way.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::tests::Temp;

    #[test]
    fn lock_ends_with_the_guard_while_a_second_open_file_stays() {
        let temp = Temp::new("lock-guard");
        let path = temp.0.join("lock");
        let held = Locked::new(File::create(&path).unwrap());
        flock(&*held, FlockOperation::NonBlockingLockExclusive).unwrap();
        // What a child has between fork and exec.
        let copy = held.try_clone().unwrap();
        let other = File::open(&path).unwrap();
        assert!(flock(&other, FlockOperation::NonBlockingLockExclusive).is_err());
        drop(held);
        flock(&other, FlockOperation::NonBlockingLockExclusive).unwrap();
        drop(copy);
    }
}
