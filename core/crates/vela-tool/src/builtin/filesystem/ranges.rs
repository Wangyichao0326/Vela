//! Validate and merge inclusive filesystem ranges.

use vela_protocol::ModelFacingError;

use super::limits::MAX_RANGES;

pub(super) fn normalize_ranges(ranges: &[[usize; 2]]) -> Result<Vec<[usize; 2]>, ModelFacingError> {
    if !(1..=MAX_RANGES).contains(&ranges.len()) {
        return Err(ModelFacingError::invalid_tool_args(
            "invalid_range_count: provide 1 to 64 ranges",
        ));
    }
    for (index, &[start, end]) in ranges.iter().enumerate() {
        if start == 0 || end < start {
            return Err(ModelFacingError::invalid_tool_args(format!(
                "invalid_range: ranges[{index}] must satisfy 1 <= start <= end"
            )));
        }
    }
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut merged: Vec<[usize; 2]> = Vec::new();
    for [start, end] in sorted {
        if let Some(last) = merged.last_mut()
            && start <= last[1].saturating_add(1)
        {
            last[1] = last[1].max(end);
        } else {
            merged.push([start, end]);
        }
    }
    Ok(merged)
}
