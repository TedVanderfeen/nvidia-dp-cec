// SPDX-License-Identifier: GPL-2.0 OR MIT

//! EDID parsing, ported from `src/edid.c`.

/// EDID block size.
pub(crate) const EDID_BLOCK: usize = 128;

const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Why no physical address was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdidError {
    /// The EDID has no HDMI Vendor-Specific Data Block (`-ENOENT`).
    NotFound,
    /// Not an EDID, or a malformed CTA-861 block (`-EINVAL`).
    Invalid,
}

fn valid_base(edid: &[u8]) -> bool {
    edid.len() >= EDID_BLOCK && edid[..EDID_HEADER.len()] == EDID_HEADER
}

/// Three-letter manufacturer ID from the base block (ASCII).
pub(crate) fn manufacturer(edid: &[u8]) -> Result<[u8; 3], EdidError> {
    if !valid_base(edid) {
        return Err(EdidError::Invalid);
    }
    let id = u16::from_be_bytes([edid[8], edid[9]]);
    let letter = |shift: u32| b'@' + ((id >> shift) & 0x1f) as u8;
    Ok([letter(10), letter(5), letter(0)])
}

/// CEC physical address from the HDMI Vendor-Specific Data Block (IEEE OUI
/// 00-0C-03) in the first CTA-861 extension block that has one. Only the
/// blocks present in `edid` are scanned, whatever the extension count says.
pub(crate) fn phys_addr(edid: &[u8]) -> Result<u16, EdidError> {
    if !valid_base(edid) {
        return Err(EdidError::Invalid);
    }
    let blocks = (1 + usize::from(edid[126])).min(edid.len() / EDID_BLOCK);

    for ext in edid[EDID_BLOCK..blocks * EDID_BLOCK].chunks_exact(EDID_BLOCK) {
        let dtd_start = usize::from(ext[2]);

        // CTA-861 extension tag; DTD offset 0: no data blocks or DTDs, 4: no data blocks.
        if ext[0] != 0x02 || dtd_start < 4 {
            continue;
        }
        let dtd_start = dtd_start.min(EDID_BLOCK - 1);

        let mut i = 4;
        while i < dtd_start {
            let tag = ext[i] >> 5;
            let n = usize::from(ext[i] & 0x1f);

            if i + 1 + n > dtd_start {
                return Err(EdidError::Invalid);
            }
            if tag == 3 && n >= 5 && ext[i + 1..i + 4] == [0x03, 0x0c, 0x00] {
                return Ok(u16::from_be_bytes([ext[i + 4], ext[i + 5]]));
            }
            i += 1 + n;
        }
    }
    Err(EdidError::NotFound)
}
