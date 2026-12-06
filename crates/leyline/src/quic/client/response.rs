use bytes::BytesMut;
use leyline_quiche as quiche;
use quiche::h3::NameValue;

use crate::wire::{BlockReader, ResponseBlock, ResponseState};

pub(super) fn response_block(
    state: &mut ResponseState,
    list: &[quiche::h3::Header],
) -> Result<ResponseBlock, &'static str> {
    let mut slab = BytesMut::new();
    let mut block = BlockReader::new(*state, &mut slab);
    for header in list {
        block.field(header.name(), header.value(), false);
    }
    block.finish(state)
}
