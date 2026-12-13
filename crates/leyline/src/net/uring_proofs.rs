use super::{pbuf_slice_bounds, validate_pbuf_layout};

#[kani::proof]
fn pbuf_ring_index_and_bounds_never_overflow_or_oob() {
    assert!(validate_pbuf_layout(16, 0).is_none());
    assert!(validate_pbuf_layout(16, (u32::MAX as usize) + 1).is_none());
    assert_eq!(
        validate_pbuf_layout(32_768, u32::MAX as usize),
        Some(32_768usize * (u32::MAX as usize))
    );

    let bad_entries: u16 = kani::any();
    if !bad_entries.is_power_of_two() {
        assert!(validate_pbuf_layout(bad_entries, 4096).is_none());
    }

    let shift: u8 = kani::any();
    kani::assume(shift <= 15);
    let entries: u16 = 1u16 << shift;
    let buf_shift: u8 = kani::any();
    kani::assume(buf_shift <= 31);
    let buf_size: usize = 1usize << buf_shift;
    let total_bytes = validate_pbuf_layout(entries, buf_size).expect("valid pbuf layout");
    assert!(total_bytes <= isize::MAX as usize);

    let bid: u16 = kani::any();
    let len: usize = kani::any();
    match pbuf_slice_bounds(entries, buf_size, bid, len) {
        None => {
            assert!(bid >= entries || len > buf_size);
        }
        Some((start, end)) => {
            assert!(bid < entries);
            assert!(len <= buf_size);
            assert!(start <= end);
            assert!(end <= total_bytes);
            assert_eq!(end - start, len);
        }
    }

    let tail: u16 = kani::any();
    let mask = entries - 1;
    assert!((tail & mask) < entries);
    assert!((tail.wrapping_add(1) & mask) < entries);
}

#[kani::proof]
fn pbuf_ring_non_power_of_two_buf_size_never_overflows() {
    let shift: u8 = kani::any();
    kani::assume(shift <= 8);
    let entries: u16 = 1u16 << shift;
    let buf_size_u8: u8 = kani::any();
    kani::assume(buf_size_u8 > 0);
    let buf_size = usize::from(buf_size_u8);
    let total_bytes = validate_pbuf_layout(entries, buf_size).expect("valid non-pow2 layout");

    let bid: u16 = kani::any();
    let len: usize = kani::any();
    match pbuf_slice_bounds(entries, buf_size, bid, len) {
        None => assert!(bid >= entries || len > buf_size),
        Some((start, end)) => {
            assert!(bid < entries);
            assert!(len <= buf_size);
            assert!(start <= end);
            assert!(end <= total_bytes);
            assert_eq!(end - start, len);
        }
    }
}
