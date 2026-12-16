pub mod blake3;
pub(crate) mod bytes_to_field;

pub(crate) fn checked_sum(lens: &[usize]) -> crate::VidResult<usize> {
    lens.iter()
        .try_fold(0usize, |sum, &len| sum.checked_add(len))
        .ok_or_else(|| crate::VidError::Argument("lengths overflow".into()))
}
