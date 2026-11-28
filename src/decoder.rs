use crate::header::{HEADER_SIZE, SIGNATURE, VERSION, layout_identifier};
use anyhow::{Context, Result, anyhow};
use primitive_types::H256;
use starkom_ff::PrimeField256;

/// The size of the words of the pool and of the inline words of the stream, in bytes.
const WORD_SIZE: usize = 32;

/// Decodes SCPF data.
///
/// [`Self::new`] checks the header and finds the pool, then callers read the items of the stream in
/// order and call [`Self::finish`], which checks that the stream ends exactly at the end of the
/// data. The order and the meaning of the items, i.e. the layout of the stream, are those of the
/// [`Encoder`](crate::Encoder) that encoded the data.
///
/// The decoder performs all the checks of the format (see the "Decoding" section of `FORMAT.md`),
/// and every method returns an error if the data is invalid. Like the format, it accepts
/// non-canonical encodings: varints longer than needed, and pool words that the stream never refers
/// to, that appear more than once, or that are in any order.
#[derive(Debug, Clone)]
pub struct Decoder<'a> {
    /// The words of the pool.
    pool: &'a [u8],

    /// The part of the stream that hasn't been read yet.
    stream: &'a [u8],
}

impl<'a> Decoder<'a> {
    /// Opens the SCPF data of a root message of type `M`, checking its header.
    ///
    /// The data must start with the `SCPF` signature, its major version number must be that of
    /// [`VERSION`], all the reserved bytes of its header must be 0, its layout identifier must be
    /// the [one of `M`](`layout_identifier`), and its pool must fit in it. The minor and patch
    /// version numbers are ignored.
    pub fn new<M: prost::Name>(data: &'a [u8]) -> Result<Self> {
        let header = data
            .get(..HEADER_SIZE)
            .context("the SCPF data is shorter than its header")?;
        if header[0..4] != SIGNATURE[..] {
            return Err(anyhow!("the data doesn't start with the SCPF signature"));
        }
        if header[8] != VERSION[0] {
            return Err(anyhow!(
                "unsupported SCPF major version {} (expected {})",
                header[8],
                VERSION[0]
            ));
        }
        let reserved = [&header[4..8], &header[11..16], &header[52..64]];
        if reserved
            .iter()
            .any(|bytes| bytes.iter().any(|&byte| byte != 0))
        {
            return Err(anyhow!("non-zero reserved byte in the SCPF header"));
        }
        if header[16..48] != *layout_identifier::<M>().as_bytes() {
            return Err(anyhow!(
                "the SCPF data doesn't have the layout identifier of {}",
                M::full_name()
            ));
        }
        let pool_size = u32::from_be_bytes(header[48..52].try_into().unwrap());
        let rest = &data[HEADER_SIZE..];
        let pool_length = usize::try_from(pool_size)
            .ok()
            .and_then(|size| size.checked_mul(WORD_SIZE))
            .filter(|&length| length <= rest.len())
            .with_context(|| {
                format!("the SCPF pool of {pool_size} words doesn't fit in the data")
            })?;
        let (pool, stream) = rest.split_at(pool_length);
        Ok(Self { pool, stream })
    }

    /// Reads an unsigned integer, encoded as a varint. Longer encodings than needed are accepted.
    pub fn read_u64(&mut self) -> Result<u64> {
        let (&first, rest) = self.stream.split_first().context("truncated SCPF varint")?;
        // The number of leading one bits of the first byte is the number of bytes that follow it.
        let length = first.leading_ones() as usize;
        let bytes = rest.get(..length).context("truncated SCPF varint")?;
        let mut value = if length < 8 {
            u64::from(first) & ((1 << (7 - length)) - 1)
        } else {
            0
        };
        for &byte in bytes {
            value = (value << 8) | u64::from(byte);
        }
        self.stream = &rest[length..];
        Ok(value)
    }

    /// Reads a `usize`, encoded as a varint, failing if it doesn't fit in a `usize`.
    pub fn read_usize(&mut self) -> Result<usize> {
        let value = self.read_u64()?;
        usize::try_from(value).with_context(|| format!("the SCPF varint {value} is too large"))
    }

    /// Reads a boolean, encoded as a varint, failing unless it's 1 (true) or 0 (false).
    pub fn read_bool(&mut self) -> Result<bool> {
        match self.read_u64()? {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(anyhow!("invalid SCPF boolean {value}")),
        }
    }

    /// Reads a field element, encoded as an inline word holding its integer value in big-endian
    /// byte order, failing unless the value is canonical, i.e. less than the modulus.
    pub fn read_scalar<F: PrimeField256>(&mut self) -> Result<F> {
        const { assert!(F::LEN == WORD_SIZE) }
        let word = self
            .stream
            .get(..WORD_SIZE)
            .context("truncated SCPF inline word")?;
        let value = F::try_from_be_bytes(word)
            .into_option()
            .context("non-canonical SCPF field element")?;
        self.stream = &self.stream[WORD_SIZE..];
        Ok(value)
    }

    /// Reads `count` field elements in order, each one decoded as by [`Self::read_scalar`].
    pub fn read_scalars<F: PrimeField256>(&mut self, count: usize) -> Result<Vec<F>> {
        (0..count).map(|_| self.read_scalar()).collect()
    }

    /// Reads a hash, stored in the pool and encoded as a pool reference, failing unless the
    /// reference is less than the pool size.
    pub fn read_hash(&mut self) -> Result<H256> {
        let index = self.read_u64()?;
        let pool_size = self.pool.len() / WORD_SIZE;
        let position = usize::try_from(index)
            .ok()
            .filter(|&position| position < pool_size)
            .with_context(|| {
                format!("SCPF pool reference {index} out of range (the pool has {pool_size} words)")
            })?;
        let start = position * WORD_SIZE;
        Ok(H256::from_slice(&self.pool[start..(start + WORD_SIZE)]))
    }

    /// Reads `count` hashes in order, each one decoded as by [`Self::read_hash`].
    pub fn read_hashes(&mut self, count: usize) -> Result<Vec<H256>> {
        (0..count).map(|_| self.read_hash()).collect()
    }

    /// Finishes decoding, failing unless the whole stream was read, i.e. unless the stream ends
    /// exactly at the end of the data.
    pub fn finish(self) -> Result<()> {
        if self.stream.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "{} bytes of SCPF data after the end of the stream",
                self.stream.len()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Encoder;
    use starkom_bluesky::Scalar as BS;
    use starkom_ff::Field;

    /// The root message of the SCPF data of most tests.
    type Root = prost_types::Timestamp;

    fn parse(s: &'static str) -> H256 {
        s.parse().unwrap()
    }

    /// Returns the header of SCPF data with [`Root`] as root message and the given pool size.
    fn header(pool_size: u32) -> Vec<u8> {
        [
            &b"SCPF"[..],
            &[0, 0, 0, 0][..],
            &VERSION[..],
            &[0, 0, 0, 0, 0][..],
            layout_identifier::<Root>().as_bytes(),
            &pool_size.to_be_bytes()[..],
            &[0; 12][..],
        ]
        .concat()
    }

    /// Returns SCPF data with [`Root`] as root message, the given pool, and the given stream.
    fn data(pool: &[H256], stream: &[u8]) -> Vec<u8> {
        let mut data = header(pool.len() as u32);
        for word in pool {
            data.extend_from_slice(word.as_bytes());
        }
        data.extend_from_slice(stream);
        data
    }

    #[test]
    fn test_empty_data() {
        let data = header(0);
        let decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.finish().is_ok());
    }

    fn test_read_u64_impl(stream: &[u8], expected: u64) {
        let data = data(&[], stream);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_u64().unwrap(), expected);
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_read_u64() {
        test_read_u64_impl(&[0x00], 0);
        test_read_u64_impl(&[0x01], 1);
        test_read_u64_impl(&[0x7f], 127);
        test_read_u64_impl(&[0x80, 0x80], 128);
        test_read_u64_impl(&[0x81, 0x2c], 300);
        test_read_u64_impl(&[0xbf, 0xff], 16383);
        test_read_u64_impl(&[0xc0, 0x40, 0x00], 16384);
        test_read_u64_impl(&[0xdf, 0xff, 0xff], (1 << 21) - 1);
        test_read_u64_impl(&[0xe0, 0x20, 0x00, 0x00], 1 << 21);
        test_read_u64_impl(&[0xef, 0xff, 0xff, 0xff], (1 << 28) - 1);
        test_read_u64_impl(&[0xf0, 0x10, 0x00, 0x00, 0x00], 1 << 28);
        test_read_u64_impl(&[0xf7, 0xff, 0xff, 0xff, 0xff], (1 << 35) - 1);
        test_read_u64_impl(&[0xf8, 0x08, 0x00, 0x00, 0x00, 0x00], 1 << 35);
        test_read_u64_impl(&[0xfb, 0xff, 0xff, 0xff, 0xff, 0xff], (1 << 42) - 1);
        test_read_u64_impl(&[0xfc, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00], 1 << 42);
        test_read_u64_impl(&[0xfd, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], (1 << 49) - 1);
        test_read_u64_impl(&[0xfe, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], 1 << 49);
        test_read_u64_impl(
            &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            (1 << 56) - 1,
        );
        test_read_u64_impl(&[0xff, 0x01, 0, 0, 0, 0, 0, 0, 0], 1 << 56);
        test_read_u64_impl(&[0xff; 9], u64::MAX);
    }

    #[test]
    fn test_read_u64_longer_than_needed() {
        test_read_u64_impl(&[0x80, 0x01], 1);
        test_read_u64_impl(&[0xc0, 0x00, 0x7f], 127);
        test_read_u64_impl(&[0xff, 0, 0, 0, 0, 0, 0, 0, 0x01], 1);
    }

    #[test]
    fn test_varints() {
        let data = data(
            &[],
            &[&[0x81, 0x2c, 0x07, 0x01, 0x00][..], &[0xff; 9][..]].concat(),
        );
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_u64().unwrap(), 300);
        assert_eq!(decoder.read_usize().unwrap(), 7);
        assert!(decoder.read_bool().unwrap());
        assert!(!decoder.read_bool().unwrap());
        assert_eq!(decoder.read_u64().unwrap(), u64::MAX);
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_scalars() {
        let data = data(
            &[],
            &[
                parse("0x0000000000000000000000000000000000000000000000000000000000001234")
                    .as_bytes(),
                parse("0x0000000000000000000000000000000000000000000000000000000000000000")
                    .as_bytes(),
                parse("0x7ffffffffffffffffffffffffffffffe0673ddf29e9b5547c000000000000000")
                    .as_bytes(),
            ]
            .concat(),
        );
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_scalar::<BS>().unwrap(), BS::from_const(0x1234));
        assert_eq!(
            decoder.read_scalars::<BS>(2).unwrap(),
            vec![BS::ZERO, -BS::ONE]
        );
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_hashes() {
        let pool = [
            H256::repeat_byte(0xcc),
            H256::repeat_byte(0xbb),
            H256::repeat_byte(0xaa),
        ];
        let data = data(&pool, &[2, 0, 1, 0]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_hash().unwrap(), H256::repeat_byte(0xaa));
        assert_eq!(
            decoder.read_hashes(3).unwrap(),
            vec![
                H256::repeat_byte(0xcc),
                H256::repeat_byte(0xbb),
                H256::repeat_byte(0xcc),
            ]
        );
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_long_pool_reference() {
        let pool: Vec<H256> = (1..=129u64).map(H256::from_low_u64_be).collect();
        let data = data(&pool, &[0x80, 0x80]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_hash().unwrap(), H256::from_low_u64_be(129));
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_unreferenced_pool_words() {
        let pool = [H256::repeat_byte(0xaa), H256::repeat_byte(0xaa)];
        let data = data(&pool, &[]);
        let decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_encoded_data() {
        let mut encoder = Encoder::default();
        encoder.push_usize(2);
        encoder.push_hash(H256::repeat_byte(0xaa));
        encoder.push_scalar(BS::from_const(5));
        encoder.push_bool(true);
        encoder.push_hash(H256::repeat_byte(0xbb));
        encoder.push_hash(H256::repeat_byte(0xaa));
        let data = encoder.finish::<Root>();
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert_eq!(decoder.read_usize().unwrap(), 2);
        assert_eq!(decoder.read_hash().unwrap(), H256::repeat_byte(0xaa));
        assert_eq!(decoder.read_scalar::<BS>().unwrap(), BS::from_const(5));
        assert!(decoder.read_bool().unwrap());
        assert_eq!(
            decoder.read_hashes(2).unwrap(),
            vec![H256::repeat_byte(0xbb), H256::repeat_byte(0xaa)]
        );
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_data_shorter_than_header() {
        let data = header(0);
        assert!(Decoder::new::<Root>(&data[..(HEADER_SIZE - 1)]).is_err());
    }

    #[test]
    fn test_wrong_signature() {
        let mut data = header(0);
        data[3] = b'G';
        assert!(Decoder::new::<Root>(&data).is_err());
    }

    fn test_non_zero_reserved_byte_impl(offset: usize) {
        let mut data = header(0);
        data[offset] = 1;
        assert!(Decoder::new::<Root>(&data).is_err());
    }

    #[test]
    fn test_non_zero_reserved_byte() {
        test_non_zero_reserved_byte_impl(4);
        test_non_zero_reserved_byte_impl(7);
        test_non_zero_reserved_byte_impl(11);
        test_non_zero_reserved_byte_impl(15);
        test_non_zero_reserved_byte_impl(52);
        test_non_zero_reserved_byte_impl(63);
    }

    #[test]
    fn test_other_major_version() {
        let mut data = header(0);
        data[8] = VERSION[0] + 1;
        assert!(Decoder::new::<Root>(&data).is_err());
    }

    fn test_other_minor_or_patch_version_impl(offset: usize) {
        let mut data = header(0);
        data[offset] = data[offset].wrapping_add(1);
        let decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn test_other_minor_or_patch_version() {
        test_other_minor_or_patch_version_impl(9);
        test_other_minor_or_patch_version_impl(10);
    }

    #[test]
    fn test_other_layout_identifier() {
        let data = header(0);
        assert!(Decoder::new::<prost_types::Duration>(&data).is_err());
    }

    #[test]
    fn test_truncated_pool() {
        let data = header(1);
        assert!(Decoder::new::<Root>(&data).is_err());
    }

    #[test]
    fn test_largest_pool_size() {
        let data = header(u32::MAX);
        assert!(Decoder::new::<Root>(&data).is_err());
    }

    #[test]
    fn test_missing_varint() {
        let data = header(0);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_u64().is_err());
    }

    #[test]
    fn test_truncated_varint() {
        let data = data(&[], &[0xc0, 0x40]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_u64().is_err());
    }

    #[test]
    fn test_invalid_bool() {
        let data = data(&[], &[2]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_bool().is_err());
    }

    #[test]
    fn test_truncated_inline_word() {
        let data = data(&[], &[0; 31]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_scalar::<BS>().is_err());
    }

    #[test]
    fn test_non_canonical_scalar() {
        let modulus = parse("0x7ffffffffffffffffffffffffffffffe0673ddf29e9b5547c000000000000001");
        let data = data(&[], modulus.as_bytes());
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_scalar::<BS>().is_err());
    }

    #[test]
    fn test_pool_reference_out_of_range() {
        let data = data(&[H256::repeat_byte(0xaa)], &[1]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        assert!(decoder.read_hash().is_err());
    }

    #[test]
    fn test_trailing_data() {
        let data = data(&[], &[0x05, 0x06]);
        let mut decoder = Decoder::new::<Root>(&data).unwrap();
        decoder.read_u64().unwrap();
        assert!(decoder.finish().is_err());
    }
}
