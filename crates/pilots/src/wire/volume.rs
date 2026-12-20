//! Measure packet mix during the opt-in local time exercise. No payloads,
//! addresses or identities are included. Count only protocol identifiers.
use std::{collections::HashMap, sync::{LazyLock, Mutex}};

type Counts = HashMap<String, (u64, u64)>;
static TOTALS: LazyLock<Mutex<Counts>> = LazyLock::new(Default::default);
static ACTIONS: LazyLock<Mutex<Counts>> = LazyLock::new(Default::default);

pub(super) fn note(label: &str, bytes: usize) {
    count(&TOTALS, label, bytes)
}

pub(crate) fn action(label: &str) {
    count(&ACTIONS, label, 1)
}

fn count(ledger: &Mutex<Counts>, label: &str, bytes: usize) {
    if label.len() > 60 || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return;
    }
    let mut totals = ledger.lock().unwrap();
    if let Some((n, size)) = totals.get_mut(label) {
        *n += 1;
        *size += bytes as u64;
    } else if totals.len() < 256 {
        totals.insert(label.to_owned(), (1, bytes as u64));
    }
}

pub(crate) fn report() {
    display("messages", &TOTALS);
    display("actions", &ACTIONS);
}

fn display(name: &str, ledger: &Mutex<Counts>) {
    let mut counts = std::mem::take(&mut *ledger.lock().unwrap()).into_iter().collect::<Vec<_>>();
    counts.sort_unstable_by_key(|(_, (_, bytes))| std::cmp::Reverse(*bytes));
    let stats = counts.into_iter().take(14)
        .map(|(label, (n, bytes))| format!("{label}={n}/{bytes}"))
        .collect::<Vec<_>>().join(" ");
    eprintln!("{name} {stats}");
}
