//! Page-run helpers for codec tests here and in the PV backend.
use crate::snapshot::pages::Scanner;

/// `bytes`, a whole number of units, in run form: its run list, then its
/// stored units, as the PV worker writes RAM.
pub fn run_form(bytes: &[u8]) -> Vec<u8> {
    let mut scanner = Scanner::new();
    let mut stored = vec![];
    scanner
        .push(bytes, |span| {
            stored.extend_from_slice(&bytes[span]);
            Ok(())
        })
        .expect("whole units");
    let mut form = vec![];
    scanner.finish().write(&mut form).expect("writing to a Vec");
    form.extend(stored);
    form
}
