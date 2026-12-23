//! Layout arithmetic for already-sized fields on the 64-bit targets.
//! The order matters. Pad before each field and round the final stride
//! to the strictest alignment, including when the last field is small.

use super::align_up;

pub(crate) struct Packing {
    pub(crate) end: usize,
    pub(crate) align: usize,
}

impl Packing {
    pub(crate) fn at(start: usize) -> Self {
        Self {
            end: start,
            align: 1,
        }
    }

    pub(crate) fn place(&mut self, size: usize, align: usize) -> usize {
        let offset = align_up(self.end, align);
        self.end = offset + size;
        self.align = self.align.max(align);
        offset
    }

    pub(crate) fn size(&self) -> usize {
        align_up(self.end, self.align)
    }
}

/// All nonempty variants start at a common offset after the u32 tag.
/// Empty cases need just the tag. The stride must fit the largest end,
/// which can come from a different case than the strictest alignment.
pub(crate) struct TaggedUnion {
    pub(crate) payload_offset: usize,
    pub(crate) align: usize,
    end: usize,
}

impl TaggedUnion {
    const TAG_SIZE: usize = size_of::<u32>();

    pub(crate) fn new(payload_align: usize) -> Self {
        Self {
            payload_offset: align_up(Self::TAG_SIZE, payload_align),
            align: align_of::<u32>().max(payload_align),
            end: Self::TAG_SIZE,
        }
    }

    /// The offset between the tag and the payload for a field that fits there.
    pub(crate) fn room_beside_tag(&self, size: usize, align: usize) -> Option<usize> {
        let start = align_up(Self::TAG_SIZE, align);
        (start + size <= self.payload_offset).then_some(start)
    }

    pub(crate) fn add_variant(&mut self, fields: Option<Packing>) -> usize {
        let end = fields.map_or(Self::TAG_SIZE, |fields| fields.end);
        self.end = self.end.max(end);
        end
    }

    pub(crate) fn size(&self) -> usize {
        align_up(self.end, self.align)
    }
}
