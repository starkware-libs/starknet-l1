use proptest::prelude::*;

use super::*;

const SLH_SHA2: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const SLH_BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;

#[test]
fn a_set_lists_its_members_in_tag_order_whatever_order_they_were_given_in() {
    let given_backwards = SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2]).unwrap();
    let given_forwards = SchemeSet::new(&[SLH_SHA2, SLH_BLAKE2S]).unwrap();
    assert_eq!(given_backwards, given_forwards);
    assert_eq!(
        given_backwards.iter().collect::<Vec<_>>(),
        vec![SLH_SHA2, SLH_BLAKE2S]
    );
    assert_eq!(given_backwards.num_schemes(), 2);
    assert_eq!(given_backwards.first(), SLH_SHA2);
    assert!(given_backwards.contains(SLH_SHA2));
    assert!(given_backwards.contains(SLH_BLAKE2S));
}

#[test]
fn a_set_of_one_scheme_is_that_scheme_alone() {
    for scheme in SignatureScheme::ALL {
        let single = SchemeSet::single(scheme);
        assert_eq!(single, SchemeSet::new(&[scheme]).unwrap());
        assert_eq!(single.iter().collect::<Vec<_>>(), vec![scheme]);
        assert_eq!(single.num_schemes(), 1);
        assert_eq!(single.first(), scheme);
        assert_eq!(single.to_string(), scheme.name());
        for other in SignatureScheme::ALL {
            assert_eq!(single.contains(other), other == scheme);
        }
    }
}

#[test]
fn every_scheme_can_be_a_member() {
    let all = SchemeSet::all();
    assert_eq!(all, SchemeSet::new(&SignatureScheme::ALL).unwrap());
    assert_eq!(
        all.iter().collect::<Vec<_>>(),
        SignatureScheme::ALL.to_vec()
    );
    assert_eq!(all.num_schemes(), SignatureScheme::ALL.len());
}

#[test]
fn an_empty_list_and_a_repeated_scheme_are_refused() {
    assert_eq!(SchemeSet::new(&[]), Err(SchemeSetError::Empty));
    assert_eq!(
        SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2, SLH_BLAKE2S, SLH_SHA2]),
        Err(SchemeSetError::Repeated(SLH_BLAKE2S))
    );
}

#[test]
fn a_set_shows_its_members_names_joined_by_commas() {
    let set = SchemeSet::new(&[SLH_BLAKE2S, SLH_SHA2]).unwrap();
    assert_eq!(set.to_string(), "SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s");
    assert_eq!(
        format!("{set:?}"),
        "SchemeSet[SLH-DSA-SHA2-128s,SLH-BLAKE2s-128s]"
    );
}

#[test]
fn the_errors_say_what_is_wrong() {
    assert_eq!(SchemeSetError::Empty.to_string(), "no signature scheme");
    assert_eq!(
        SchemeSetError::Repeated(SLH_SHA2).to_string(),
        "signature scheme SLH-DSA-SHA2-128s named more than once"
    );
}

proptest! {
    /// A set built from any non-empty list without repeats has exactly the list's schemes, in
    /// tag order.
    #[test]
    fn a_set_has_exactly_the_schemes_it_was_given(
        chosen in proptest::sample::subsequence(
            SignatureScheme::ALL.to_vec(),
            1..=SignatureScheme::ALL.len(),
        ),
        reversed in any::<bool>(),
    ) {
        let mut given = chosen.clone();
        if reversed {
            given.reverse();
        }
        let set = SchemeSet::new(&given).unwrap();
        prop_assert_eq!(set.iter().collect::<Vec<_>>(), chosen.clone());
        prop_assert_eq!(set.num_schemes(), chosen.len());
        for scheme in SignatureScheme::ALL {
            prop_assert_eq!(set.contains(scheme), chosen.contains(&scheme));
        }
    }
}
