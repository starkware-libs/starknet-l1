use super::*;

#[test]
fn concurrency_limits_require_a_positive_supported_permit_count() {
    for limit in [1, Semaphore::MAX_PERMITS] {
        assert_eq!(
            concurrency_limit("limit", limit)
                .unwrap()
                .available_permits(),
            limit
        );
    }
    for limit in [0, Semaphore::MAX_PERMITS + 1] {
        assert_eq!(
            concurrency_limit("limit", limit).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
