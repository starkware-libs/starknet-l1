use std::fs;

use starknet_pq_ledger_core::{SignatureScheme, SigningKey};

use super::{AccountKeyFile, KeyFileError, MAX_KEY_FILE_BYTES};

/// 48 bytes, every nibble value among their digits.
const SEED_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn key_line(scheme_name: &str, seed_hex: &str) -> String {
    format!("{scheme_name} {seed_hex}\n")
}

fn refusal(text: &str) -> KeyFileError {
    let Err(error) = AccountKeyFile::parse(text) else {
        panic!("a key line that should be refused was accepted");
    };
    error
}

#[test]
fn a_key_line_round_trips_for_every_scheme() {
    for scheme in SignatureScheme::ALL {
        let line = key_line(scheme.name(), SEED_HEX);
        let key_file = AccountKeyFile::parse(&line).unwrap();
        assert_eq!(*key_file.to_line(), line);
        let seed: Vec<u8> = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef].repeat(6);
        assert_eq!(key_file.seed(), seed);
        let expected = SigningKey::from_seed(scheme, &seed).unwrap();
        assert_eq!(key_file.signing_key().public_key(), expected.public_key());
    }
}

#[test]
fn every_byte_of_a_seed_is_written_in_lowercase_hex_and_read_back() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let all_bytes: Vec<u8> = (0..=u8::MAX).collect();
    // The last chunk is filled up from the start of the range.
    for chunk in all_bytes.chunks(scheme.seed_bytes()) {
        let seed: Vec<u8> = chunk
            .iter()
            .chain(&all_bytes)
            .copied()
            .take(scheme.seed_bytes())
            .collect();
        let seed_hex: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
        let line = AccountKeyFile::from_seed(scheme, &seed).unwrap().to_line();
        assert_eq!(*line, key_line(scheme.name(), &seed_hex));
        assert_eq!(AccountKeyFile::parse(&line).unwrap().seed(), seed);
    }
}

#[test]
fn only_lowercase_hex_digits_are_read() {
    let scheme_name = SignatureScheme::SlhBlake2s128s.name();
    // A line break makes a second line, which has its own refusal.
    for digit in (0..=u8::MAX).map(char::from).filter(|&digit| digit != '\n') {
        // Each in the place of the high and of the low digit of a byte.
        for place in [0, 1] {
            let mut seed_hex: Vec<char> = SEED_HEX.chars().collect();
            seed_hex[place] = digit;
            let seed_hex: String = seed_hex.into_iter().collect();
            let parsed = AccountKeyFile::parse(&key_line(scheme_name, &seed_hex));
            if matches!(digit, '0'..='9' | 'a'..='f') {
                assert_eq!(
                    *parsed.ok().unwrap().to_line(),
                    key_line(scheme_name, &seed_hex)
                );
            } else {
                // A digit past ASCII is two bytes of UTF-8, which makes their number odd.
                assert!(matches!(parsed, Err(KeyFileError::NotHex)), "{digit:?}");
            }
        }
    }
}

#[test]
fn one_trailing_newline_is_accepted_and_a_second_line_is_not() {
    let name = SignatureScheme::SlhBlake2s128s.name();
    let line = format!("{name} {SEED_HEX}");
    for accepted in [line.clone(), format!("{line}\n")] {
        assert_eq!(
            *AccountKeyFile::parse(&accepted).unwrap().to_line(),
            format!("{line}\n")
        );
    }
    for refused in [
        format!("{line}\n\n"),
        format!("{line}\n{line}\n"),
        format!("\n{line}"),
    ] {
        assert!(matches!(refusal(&refused), KeyFileError::NotOneLine));
    }
}

#[test]
fn a_short_seed_an_odd_hex_digit_and_an_unknown_scheme_are_refused() {
    let name = SignatureScheme::SlhBlake2s128s.name();

    let short = refusal(&key_line(name, &SEED_HEX[2..]));
    let KeyFileError::WrongLength(length_error) = &short else {
        panic!("a short seed: {short}");
    };
    assert_eq!((length_error.expected, length_error.len), (48, 47));

    let odd = refusal(&key_line(name, &SEED_HEX[1..]));
    assert!(matches!(odd, KeyFileError::NotHex), "{odd}");

    let unknown = refusal(&key_line("SLH-SECRETNAME-1", SEED_HEX));
    assert!(matches!(unknown, KeyFileError::UnknownScheme), "{unknown}");

    for error in [short, odd, unknown] {
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(!message.contains("SECRETNAME"), "{message}");
            assert!(!message.contains("0123"), "{message}");
            assert!(!message.contains("cdef"), "{message}");
        }
    }
}

#[test]
fn text_without_a_scheme_or_a_seed_is_refused() {
    assert!(matches!(refusal(SEED_HEX), KeyFileError::UnknownScheme));
    let no_seed = refusal(SignatureScheme::SlhBlake2s128s.name());
    assert!(matches!(no_seed, KeyFileError::WrongLength(error) if error.len == 0));
}

#[test]
fn a_line_that_is_not_framed_as_a_key_line_is_refused() {
    let name = SignatureScheme::SlhBlake2s128s.name();
    let lowercase_name = name.to_ascii_lowercase();
    for (case, text, variant) in [
        ("CRLF ending", format!("{name} {SEED_HEX}\r\n"), "NotHex"),
        (
            "leading space",
            format!(" {name} {SEED_HEX}\n"),
            "UnknownScheme",
        ),
        ("trailing space", format!("{name} {SEED_HEX} \n"), "NotHex"),
        ("two spaces", format!("{name}  {SEED_HEX}\n"), "NotHex"),
        ("a tab", format!("{name}\t{SEED_HEX}\n"), "UnknownScheme"),
        (
            "lowercase name",
            format!("{lowercase_name} {SEED_HEX}\n"),
            "UnknownScheme",
        ),
        ("empty input", String::new(), "UnknownScheme"),
        ("a lone newline", "\n".to_owned(), "UnknownScheme"),
    ] {
        // No variant here holds any of the input.
        assert_eq!(format!("{:?}", refusal(&text)), variant, "{case}");
    }
}

#[test]
fn a_seed_of_the_wrong_length_makes_no_key_file() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    for num_bytes in [0, 47, 49] {
        let Err(error) = AccountKeyFile::from_seed(scheme, &vec![7; num_bytes]) else {
            panic!("a seed of {num_bytes} bytes was accepted");
        };
        assert!(matches!(error, KeyFileError::WrongLength(error) if error.len == num_bytes));
    }
}

#[test]
fn a_file_is_read_up_to_its_cap_and_refused_past_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("key");
    let line = key_line(SignatureScheme::SlhBlake2s128s.name(), SEED_HEX);
    fs::write(&path, &line).unwrap();
    assert_eq!(*AccountKeyFile::read(&path).unwrap().to_line(), line);

    fs::write(&path, vec![b'a'; MAX_KEY_FILE_BYTES]).unwrap();
    assert!(matches!(
        AccountKeyFile::read(&path),
        Err(KeyFileError::UnknownScheme)
    ));
    fs::write(&path, vec![b'a'; MAX_KEY_FILE_BYTES + 1]).unwrap();
    assert!(matches!(
        AccountKeyFile::read(&path),
        Err(KeyFileError::TooLong)
    ));
}

#[test]
fn a_file_that_is_missing_or_not_utf8_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("key");
    assert!(matches!(
        AccountKeyFile::read(&path),
        Err(KeyFileError::Io(_))
    ));
    fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(matches!(
        AccountKeyFile::read(&path),
        Err(KeyFileError::UnknownScheme)
    ));
}

#[test]
fn two_random_keys_differ() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let first = AccountKeyFile::random(scheme).unwrap();
    let second = AccountKeyFile::random(scheme).unwrap();
    assert_eq!(first.seed().len(), scheme.seed_bytes());
    assert_ne!(first.seed(), second.seed());
}
