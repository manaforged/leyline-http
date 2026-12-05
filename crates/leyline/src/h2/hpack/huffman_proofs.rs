use super::refill_word;

#[kani::proof]
#[kani::unwind(10)]
fn huffman_u64_refill_matches_byte_by_byte_model() {
    let acc_bits: u8 = kani::any();
    kani::assume(acc_bits <= 56);
    let raw_acc: u64 = kani::any();
    let mask = if acc_bits == 0 {
        0
    } else {
        !0u64 << (64 - acc_bits)
    };
    let acc = raw_acc & mask;
    let bytes: [u8; 8] = kani::any();
    let word = u64::from_be_bytes(bytes);

    let (got_acc, got_bits, got_consumed) = refill_word(acc, acc_bits, word);

    let mut model_acc = acc;
    let mut model_bits = acc_bits;
    let mut model_i = 0usize;
    while model_i < 8 && model_bits <= 56 {
        model_acc |= (bytes[model_i] as u64) << (56 - model_bits);
        model_bits += 8;
        model_i += 1;
    }

    assert_eq!(got_acc, model_acc);
    assert_eq!(got_bits, model_bits);
    assert_eq!(got_consumed, model_i);
}
