//! Read the entries of a rendered boot archive: uncompressed newc archives one
//! after another, NULs between them, as Linux and the engine read them.

/// One newc entry and where its parts lie in the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The path: the name field up to its first NUL.
    pub name: Vec<u8>,
    /// The header's thirteen numeric fields, from inode to check.
    pub fields: [u32; 13],
    /// Offset of the header in the archive.
    pub header: usize,
    /// Bytes of the name field, with its NULs.
    pub name_field: usize,
    /// Offset of the data in the archive.
    pub data: usize,
}
impl Entry {
    pub fn mode(&self) -> u32 {
        self.fields[1]
    }
    pub fn size(&self) -> usize {
        self.fields[6] as usize
    }
}

/// Every entry of `archive`, trailers included. Panics on a malformed archive.
pub fn entries(archive: &[u8]) -> Vec<Entry> {
    let mut out = vec![];
    let mut at = 0;
    while at < archive.len() {
        if archive[at] == 0 {
            at += 1;
            continue;
        }
        assert_eq!(&archive[at..at + 6], b"070701", "newc header at {at}");
        let mut fields = [0; 13];
        for (i, value) in fields.iter_mut().enumerate() {
            let hex = std::str::from_utf8(&archive[at + 6 + i * 8..at + 14 + i * 8]).unwrap();
            *value = u32::from_str_radix(hex, 16).unwrap();
        }
        let name_field = fields[11] as usize;
        let name = &archive[at + 110..at + 110 + name_field];
        assert_eq!(name.last(), Some(&0), "name field ends in NUL at {at}");
        let plain = name.iter().position(|b| *b == 0).unwrap();
        assert!(
            name[plain..].iter().all(|b| *b == 0),
            "only NULs follow the name at {at}"
        );
        let data = (at + 110 + name_field).next_multiple_of(4);
        out.push(Entry {
            name: name[..plain].to_vec(),
            fields,
            header: at,
            name_field,
            data,
        });
        at = (data + fields[6] as usize).next_multiple_of(4);
    }
    out
}

/// `archive` with every name field cut to the name and one NUL: the archive
/// the renderer writes when it aligns no file.
pub fn unaligned(archive: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(archive.len());
    let mut at = 0;
    for entry in entries(archive) {
        // NULs between archives are kept as they are.
        out.extend_from_slice(&archive[at..entry.header]);
        let plain = entry.name.len() + 1;
        out.extend_from_slice(&archive[entry.header..entry.header + 94]);
        out.extend_from_slice(format!("{plain:08x}").as_bytes());
        out.extend_from_slice(&archive[entry.header + 102..entry.header + 110]);
        out.extend_from_slice(&entry.name);
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(&archive[entry.data..entry.data + entry.size()]);
        out.resize(out.len().next_multiple_of(4), 0);
        at = (entry.data + entry.size()).next_multiple_of(4);
    }
    out.extend_from_slice(&archive[at..]);
    out
}
