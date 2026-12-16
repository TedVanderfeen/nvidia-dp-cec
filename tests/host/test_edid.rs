// SPDX-License-Identifier: GPL-2.0-or-later
//! The CEC physical address from the EDID (`shared/edid.rs`).

use crate::shared::edid::*;

fn base_block(e: &mut [u8], ext_count: u8) {
    e[..EDID_BLOCK].fill(0);
    e[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    e[8] = 0x50; // "TCL": T=20 C=3 L=12 -> 0101 0000 0110 1100
    e[9] = 0x6c;
    e[126] = ext_count;
}

/// Base block plus one CTA block: video data block, then HDMI VSDB with PA 2.0.0.0.
fn with_vsdb() -> [u8; 3 * EDID_BLOCK] {
    let mut e = [0u8; 3 * EDID_BLOCK];
    base_block(&mut e, 1);
    let c = &mut e[EDID_BLOCK..2 * EDID_BLOCK];
    c[0] = 0x02;
    c[1] = 0x03;
    let body = [0x43, 0x10, 0x04, 0x03, 0x65, 0x03, 0x0c, 0x00, 0x20, 0x00];
    c[4..4 + body.len()].copy_from_slice(&body);
    c[2] = (4 + body.len()) as u8;
    e
}

#[test]
fn hdmi_vsdb_after_another_data_block() {
    let e = with_vsdb();
    assert_eq!(phys_addr(&e[..2 * EDID_BLOCK]), Ok(0x2000));
    assert_eq!(manufacturer(&e[..EDID_BLOCK]), Ok(*b"TCL"));
}

#[test]
fn vsdb_in_a_later_cta_block() {
    let mut e = with_vsdb();
    e.copy_within(EDID_BLOCK..2 * EDID_BLOCK, 2 * EDID_BLOCK);
    e[EDID_BLOCK..2 * EDID_BLOCK].fill(0);
    e[EDID_BLOCK] = 0xf0; // block map, not CTA
    e[126] = 2;
    assert_eq!(phys_addr(&e), Ok(0x2000));
    // extension count larger than the buffer: only scan what we have
    assert_eq!(phys_addr(&e[..2 * EDID_BLOCK]), Err(EdidError::NotFound));
}

#[test]
fn no_extensions_or_no_data_blocks() {
    let mut e = [0u8; 2 * EDID_BLOCK];
    base_block(&mut e, 0);
    assert_eq!(phys_addr(&e[..EDID_BLOCK]), Err(EdidError::NotFound));
    base_block(&mut e, 1);
    e[EDID_BLOCK] = 0x02;
    e[EDID_BLOCK + 2] = 0;
    assert_eq!(phys_addr(&e), Err(EdidError::NotFound));

    // a data block running past the DTD offset is malformed
    e[EDID_BLOCK + 2] = 6;
    e[EDID_BLOCK + 4] = 0x65;
    assert_eq!(phys_addr(&e), Err(EdidError::Invalid));
}

#[test]
fn not_an_edid() {
    let e = [0u8; EDID_BLOCK];
    assert_eq!(phys_addr(&e), Err(EdidError::Invalid));
    assert_eq!(manufacturer(&e), Err(EdidError::Invalid));
    assert_eq!(phys_addr(&with_vsdb()[..EDID_BLOCK - 1]), Err(EdidError::Invalid));
}
