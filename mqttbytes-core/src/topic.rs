/// Checks if a topic or topic filter has wildcards
#[must_use]
pub fn has_wildcards(s: &str) -> bool {
    s.contains('+') || s.contains('#')
}

/// Checks if a topic is valid
#[must_use]
pub fn valid_topic(topic: &str) -> bool {
    !has_wildcards(topic)
}

/// Checks whether a topic name contains a NUL or wildcard character.
#[must_use]
#[inline]
pub fn has_invalid_topic_bytes(topic: &str) -> bool {
    let bytes = topic.as_bytes();
    #[cfg(feature = "alloc")]
    if bytes.len() >= 16 {
        return memchr::memchr3(0, b'+', b'#', bytes).is_some();
    }
    bytes.iter().any(|&byte| matches!(byte, 0 | b'+' | b'#'))
}

/// Checks if the filter is valid
///
/// <https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html#_Toc398718106>
///
#[must_use]
#[inline]
pub fn valid_filter(filter: &str) -> bool {
    let bytes = filter.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    #[cfg(feature = "alloc")]
    if bytes.len() >= 16 {
        return valid_long_filter(bytes);
    }
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'#' => return (index == 0 || bytes[index - 1] == b'/') && index + 1 == bytes.len(),
            0 => return false,
            b'+' if (index != 0 && bytes[index - 1] != b'/')
                || bytes.get(index + 1).is_some_and(|next| *next != b'/') =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

#[cfg(feature = "alloc")]
fn valid_long_filter(bytes: &[u8]) -> bool {
    let mut offset = 0;
    loop {
        let Some(relative) = memchr::memchr3(0, b'+', b'#', &bytes[offset..]) else {
            return true;
        };
        let index = offset + relative;
        let starts_level = index == 0 || bytes[index - 1] == b'/';
        match bytes[index] {
            b'+' if starts_level && bytes.get(index + 1).is_none_or(|next| *next == b'/') => {
                offset = index + 1;
            }
            b'#' => return starts_level && index + 1 == bytes.len(),
            _ => return false,
        }
    }
}

/// Checks if topic matches a filter. topic and filter validation isn't done here.
///
/// **NOTE**: 'topic' is a misnomer in the arg. this can also be used to match 2 wild subscriptions
/// **NOTE**: make sure a topic is validated during a publish and filter is validated
/// during a subscribe
#[must_use]
pub fn matches(topic: &str, filter: &str) -> bool {
    if topic.starts_with('$') {
        return false;
    }

    let mut topics = topic.split('/');
    for f in filter.split('/') {
        // "#" being the last element is validated by the broker with 'valid_filter'
        if f == "#" {
            return true;
        }

        // filter still has remaining elements
        // filter = a/b/c/# should match topci = a/b/c
        // filter = a/b/c/d should not match topic = a/b/c
        let top = topics.next();
        match top {
            Some("#") | None => return false,
            Some(t) if f != "+" && f != t => return false,
            Some(_) => {}
        }
    }

    // The filter matched only if the topic has no remaining levels.
    topics.next().is_none()
}

#[cfg(test)]
mod test {
    extern crate std;
    #[test]
    fn wildcards_are_detected_correctly() {
        assert!(!super::has_wildcards("a/b/c"));
        assert!(super::has_wildcards("a/+/c"));
        assert!(super::has_wildcards("a/b/#"));
    }

    #[test]
    fn topics_are_validated_correctly() {
        assert!(!super::valid_topic("+wrong"));
        assert!(!super::valid_topic("wro#ng"));
        assert!(!super::valid_topic("w/r/o/n/g+"));
        assert!(!super::valid_topic("wrong/#/path"));
    }

    #[test]
    fn topic_scan_checks_every_position_across_word_and_vector_boundaries() {
        for len in 1..=65 {
            let mut topic = std::vec![b'a'; len];
            assert!(!super::has_invalid_topic_bytes(
                core::str::from_utf8(&topic).unwrap()
            ));
            for index in 0..len {
                for invalid in [0, b'+', b'#'] {
                    topic[index] = invalid;
                    assert!(super::has_invalid_topic_bytes(
                        core::str::from_utf8(&topic).unwrap()
                    ));
                }
                topic[index] = b'a';
            }
        }
    }

    #[test]
    fn filters_are_validated_correctly() {
        assert!(!super::valid_filter("wrong/#/filter"));
        assert!(!super::valid_filter("wrong/wr#ng/filter"));
        assert!(!super::valid_filter("wrong/filter#"));
        assert!(super::valid_filter("correct/filter/#"));
        assert!(!super::valid_filter("wr/o+/ng"));
        assert!(!super::valid_filter("wr/+o+/ng"));
        assert!(!super::valid_filter("wron/+g"));
        assert!(super::valid_filter("cor/+/rect/+"));
    }

    #[test]
    fn long_filters_still_validate_nul_and_wildcard_placement() {
        for len in [15, 16, 512] {
            let level = "a".repeat(len);
            assert!(super::valid_filter(&level));
            assert!(super::valid_filter(&std::format!("{level}/+/終")));
            assert!(super::valid_filter(&std::format!("{level}/#")));
            assert!(!super::valid_filter(&std::format!("{level}\0/x")));
            assert!(!super::valid_filter(&std::format!("{level}+/x")));
            assert!(!super::valid_filter(&std::format!("{level}/#/x")));
        }
    }

    #[test]
    fn maximum_length_filter_with_single_level_wildcards_is_valid() {
        let filter = std::format!("{}+", "+/".repeat(32_767));
        assert_eq!(filter.len(), usize::from(u16::MAX));
        assert!(super::valid_filter(&filter));
    }

    #[test]
    fn zero_len_subscriptions_are_not_allowed() {
        assert!(!super::valid_filter(""));
    }

    #[test]
    fn dollar_subscriptions_doesnt_match_dollar_topic() {
        assert!(super::matches("sy$tem/metrics", "sy$tem/+"));
        assert!(!super::matches("$system/metrics", "$system/+"));
        assert!(!super::matches("$system/metrics", "+/+"));
    }

    #[test]
    fn topics_match_with_filters_as_expected() {
        let topic = "a/b/c";
        let filter = "a/b/c";
        assert!(super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "d/b/c";
        assert!(!super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "a/b/e";
        assert!(!super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "a/b/c/d";
        assert!(!super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "#";
        assert!(super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "a/b/c/#";
        assert!(super::matches(topic, filter));

        let topic = "a/b/c/d";
        let filter = "a/b/c";
        assert!(!super::matches(topic, filter));

        let topic = "a/b/c/d";
        let filter = "a/b/c/#";
        assert!(super::matches(topic, filter));

        let topic = "a/b/c/d/e/f";
        let filter = "a/b/c/#";
        assert!(super::matches(topic, filter));

        let topic = "a/b/c";
        let filter = "a/+/c";
        assert!(super::matches(topic, filter));
        let topic = "a/b/c/d/e";
        let filter = "a/+/c/+/e";
        assert!(super::matches(topic, filter));

        let topic = "a/b";
        let filter = "a/b/+";
        assert!(!super::matches(topic, filter));

        let filter1 = "a/b/+";
        let filter2 = "a/b/#";
        assert!(super::matches(filter1, filter2));
        assert!(!super::matches(filter2, filter1));

        let filter1 = "a/b/+";
        let filter2 = "#";
        assert!(super::matches(filter1, filter2));

        let filter1 = "a/+/c/d";
        let filter2 = "a/+/+/d";
        assert!(super::matches(filter1, filter2));
        assert!(!super::matches(filter2, filter1));

        let filter1 = "a/b/c/d/e";
        let filter2 = "a/+/+/+/e";
        assert!(super::matches(filter1, filter2));

        let filter1 = "a/+/c/+/e";
        let filter2 = "a/+/+/+/e";
        assert!(super::matches(filter1, filter2));

        let filter1 = "a/+/+/+/e";
        let filter2 = "a/+/+/+/e";
        assert!(super::matches(filter1, filter2));
    }
}
