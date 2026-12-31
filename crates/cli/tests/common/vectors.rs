//! The test vectors printed in docs/threads-vectors.md, read from the page
//! itself, for the crates' test and for duet's own types.

use std::collections::HashMap;

const FORMAT: &str = include_str!("../../../../docs/threads-vectors.md");

#[derive(Default)]
pub struct Entry {
    pub plaintext: Option<String>,
    pub header: Vec<u8>,
    pub signature: Vec<u8>,
    pub sealed: Vec<u8>,
    pub hash: Vec<u8>,
    pub log: Vec<u8>,
}

/// The two printed blocks: named values, then entries in `seq` order.
pub fn printed() -> (HashMap<String, String>, Vec<Entry>) {
    let section = FORMAT.split("\n## Test vectors\n").nth(1).unwrap();
    let blocks: Vec<&str> = section.split("```").skip(1).step_by(2).collect();
    let mut values: HashMap<String, String> = HashMap::new();
    let mut name = "";
    for line in blocks[0].trim().lines() {
        match line.strip_prefix("  ") {
            Some(value) => values.entry(name.into()).or_default().push_str(value),
            None => name = line,
        }
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut field = "";
    for line in blocks[1].trim().lines() {
        if line.starts_with("entry ") {
            entries.push(Entry::default());
            continue;
        }
        let Some(value) = line.strip_prefix("  ") else {
            field = line.trim();
            continue;
        };
        let entry = entries.last_mut().unwrap();
        let bytes = match field {
            "plaintext" => {
                entry.plaintext = Some(value.into());
                continue;
            },
            "header" => &mut entry.header,
            "signature" => &mut entry.signature,
            "sealed body" => &mut entry.sealed,
            "entry hash" => &mut entry.hash,
            "log hash" => &mut entry.log,
            other => panic!("unknown field {other}"),
        };
        bytes.extend(hex::decode(value).unwrap());
    }
    (values, entries)
}
