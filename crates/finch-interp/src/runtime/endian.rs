//! Model unaligned words over the interpreter's typed byte arrays. Only
//! the requested bytes are read. Appends and writes return fresh arrays.
use super::{Eval, Heap, MAX_VALUES, MirType, Value, invalid, limit, optional};

fn bytes<'a>(heap: &'a Heap<'_>, data: &Value) -> Eval<&'a [Value]> {
    heap.expect(&MirType::array(MirType::u8()), data)?;
    heap.items(data)
}

/// An out-of-range offset returns nil, including a negative offset.
fn position<const N: usize>(data: &[Value], offset: &Value) -> Eval<Option<usize>> {
    let start = usize::try_from(offset.signed_word()?).ok();
    Ok(start.filter(|&i| data.get(i..).is_some_and(|tail| tail.len() >= N)))
}

pub(super) fn read<const N: usize>(
    heap: &Heap<'_>,
    args: &[Value],
    dest: Option<&MirType>,
) -> Eval<Value> {
    let [data, offset, Value::Bool(little)] = args else {
        return Err(invalid("invalid endian read arguments"));
    };
    let data = bytes(heap, data)?;
    let Some(i) = position::<N>(data, offset)? else {
        return optional(heap, dest, None);
    };
    let mut word = [0u8; 8];
    for (src, dst) in data[i..i + N].iter().zip(&mut word) {
        *dst = u8::try_from(src.integer()?).map_err(|_| invalid("expected a byte"))?;
    }
    if !little {
        word[..N].reverse();
    }
    optional(heap, dest, Some(Value::word(u64::from_le_bytes(word))))
}

fn encode<const N: usize>(word: &Value, little: bool) -> Eval<[Value; N]> {
    let mut bytes = word.unsigned_word()?.to_le_bytes();
    if !little {
        bytes[..N].reverse();
    }
    Ok(std::array::from_fn(|i| Value::byte(bytes[i])))
}

pub(super) fn append<const N: usize>(heap: &mut Heap<'_>, args: &[Value]) -> Eval<Value> {
    let [data, word, Value::Bool(little)] = args else {
        return Err(invalid("invalid endian append arguments"));
    };
    let data = bytes(heap, data)?;
    if data.len() + N > MAX_VALUES {
        return Err(limit("byte array is too long"));
    }
    let mut out = Vec::with_capacity(data.len() + N);
    out.extend_from_slice(data);
    out.extend(encode::<N>(word, *little)?);
    heap.array(MirType::u8(), out)
}

pub(super) fn write<const N: usize>(
    heap: &mut Heap<'_>,
    args: &[Value],
    dest: Option<&MirType>,
) -> Eval<Value> {
    let [data, offset, word, Value::Bool(little)] = args else {
        return Err(invalid("invalid endian write arguments"));
    };
    let data = bytes(heap, data)?;
    let encoded = encode::<N>(word, *little)?;
    let Some(i) = position::<N>(data, offset)? else {
        return optional(heap, dest, None);
    };
    let mut out = data.to_vec();
    out[i..i + N].clone_from_slice(&encoded);
    let array = heap.array(MirType::u8(), out)?;
    optional(heap, dest, Some(array))
}

// Hardware conversions can quiet a signaling NaN. Preserve its sign and
// left-aligned payload explicitly, even when only discarded bits were set.
const PAYLOAD_SHIFT: u32 = f64::MANTISSA_DIGITS - f32::MANTISSA_DIGITS;

pub(super) fn widen(bits: u32) -> f64 {
    let f = f32::from_bits(bits);
    if !f.is_nan() {
        return f64::from(f);
    }
    let sign = u64::from(bits >> 31) << 63;
    let payload = u64::from(bits & 0x007f_ffff) << PAYLOAD_SHIFT;
    f64::from_bits(sign | f64::INFINITY.to_bits() | payload)
}

pub(super) fn narrow(f: f64) -> u32 {
    if !f.is_nan() {
        return (f as f32).to_bits();
    }
    let bits = f.to_bits();
    let sign = ((bits >> 63) as u32) << 31;
    let payload = ((bits & 0x000f_ffff_ffff_ffff) >> PAYLOAD_SHIFT) as u32;
    sign | f32::INFINITY.to_bits() | payload.max(1)
}
