use super::pbuf_slice_bounds;

#[kani::proof]
fn pbuf_ring_index_and_bounds_never_overflow_or_oob() {
    let shift: u8 = kani::any();
    kani::assume(shift <= 15);
    let entries: u16 = 1u16 << shift;
    let buf_shift: u8 = kani::any();
    kani::assume(buf_shift <= 20);
    let buf_size: usize = 1usize << buf_shift;
    let Some(total_bytes) = usize::from(entries)
        .checked_mul(buf_size)
        .filter(|&n| n <= isize::MAX as usize)
    else {
        return;
    };

    let bid: u16 = kani::any();
    let len: usize = kani::any();
    match pbuf_slice_bounds(entries, buf_size, bid, len) {
        None => {
            assert!(bid >= entries);
        }
        Some((start, end)) => {
            assert!(bid < entries);
            assert!(start <= end);
            assert!(end <= total_bytes);
            assert!(end - start <= buf_size);
        }
    }

    let tail: u16 = kani::any();
    let mask = entries - 1;
    assert!((tail & mask) < entries);
    assert!((tail.wrapping_add(1) & mask) < entries);
}
