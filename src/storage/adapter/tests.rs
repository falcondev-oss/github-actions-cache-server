use super::*;

#[test]
fn clamps_ranges_to_the_object() {
    assert_eq!(
        clamp_range(RangeRequest::Indexed(2, 100), 10),
        Some(ByteRange { start: 2, end: 9 }),
        "end is clamped"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromStart(3), 10),
        Some(ByteRange { start: 3, end: 9 }),
        "open"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromLast(4), 10),
        Some(ByteRange { start: 6, end: 9 }),
        "suffix"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromLast(40), 10),
        Some(ByteRange { start: 0, end: 9 }),
        "a long suffix is the whole object"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromLast(0), 10),
        None,
        "an empty suffix is unsatisfiable"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromStart(10), 10),
        None,
        "start past the end"
    );
    assert_eq!(
        clamp_range(RangeRequest::FromStart(0), 0),
        None,
        "empty object"
    );
}
