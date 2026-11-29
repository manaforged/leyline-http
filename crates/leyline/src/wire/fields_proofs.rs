use super::{Fact, iter_packed};

#[kani::proof]
#[kani::unwind(6)]
fn iter_packed_never_panics_or_overflows_on_arbitrary_bytes() {
    let raw: [u8; 24] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];

    let mut total_consumed = 0usize;
    let mut count = 0usize;
    for (name, value) in iter_packed(slice) {
        let frame = 8usize + name.len() + value.len();
        total_consumed += frame;
        assert!(total_consumed <= len);
        count += 1;
        assert!(count <= 3);
    }
    if len >= 8 {
        let nlen = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
        let vlen = u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]) as usize;
        if let Some(total) = nlen.checked_add(vlen)
            && total <= len - 8
        {
            assert!(count >= 1);
        }
    }
}

#[kani::proof]
fn seen_fact_named_matches_exact_five_headers() {
    let raw: [u8; 25] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let name = &raw[..len];

    let expected = if name.eq_ignore_ascii_case(b"alt-svc") {
        Some(Fact::AltSvc)
    } else if name.eq_ignore_ascii_case(b"set-cookie") {
        Some(Fact::Cookies)
    } else if name.eq_ignore_ascii_case(b"cf-mitigated") {
        Some(Fact::CfMitigated)
    } else if name.eq_ignore_ascii_case(b"content-encoding") {
        Some(Fact::Encoded)
    } else if name.eq_ignore_ascii_case(b"strict-transport-security") {
        Some(Fact::Hsts)
    } else {
        None
    };
    assert_eq!(Fact::named(name), expected);
}
