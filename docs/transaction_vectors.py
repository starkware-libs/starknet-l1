#!/usr/bin/env python3
"""Writes `docs/transaction_vectors.json`: bodies of transactions, their canonical encodings and
their hashes.

A second implementation of the body's encoding and hash, apart from `starknet-pq-ledger-core`: it
shares no code with it and uses Python's `hashlib` alone. `starknet-pq-ledger-core`'s tests read the
file and hold the crate to it (`crates/starknet-pq-ledger-core/src/transaction_test.rs`), so the two
agree only if both read the format the same way.

Usage: python3 docs/transaction_vectors.py > docs/transaction_vectors.json
"""

import hashlib
import json

TX_HASH_TAG = "SNPQ/TX/v0"
STRK = 0
SCHEME_TAGS = {
    "slh_dsa_sha2_128s": 1,
    "slh_blake2s_128s": 2,
    "slh_blake2s_128f": 3,
    "slh_dsa_sha2_128f": 4,
}
MINUTE = 60
HOUR = 60 * MINUTE
DAY = 24 * HOUR
WEEK = 7 * DAY
# A delay's tag is its position here: the durations a triplet or an alert can name, in seconds.
DELAY_SECONDS = [
    0,
    10 * MINUTE,
    30 * MINUTE,
    2 * HOUR,
    6 * HOUR,
    DAY,
    2 * DAY,
    4 * DAY,
    WEEK,
    2 * WEEK,
    4 * WEEK,
    8 * WEEK,
]


def ledger_hash(tag, data):
    """BLAKE2s-256 of the tag's length as a little-endian u32, the tag, then the data."""
    tag_bytes = tag.encode()
    return hashlib.blake2s(len(tag_bytes).to_bytes(4, "little") + tag_bytes + data).digest()


def uint(value, num_bytes):
    return int(value).to_bytes(num_bytes, "little")


def from_hex(text):
    assert text.startswith("0x")
    return bytes.fromhex(text[2:])


def to_hex(data):
    return "0x" + data.hex()


def optional(value, encode):
    return b"\x00" if value is None else b"\x01" + encode(value)


def list_of(items):
    """A list: its count in one byte, then its items."""
    return uint(len(items), 1) + b"".join(items)


def encode_delay(seconds):
    return uint(DELAY_SECONDS.index(seconds), 1)


def encode_triplet(triplet):
    return (
        uint(triplet["guardian_required"], 1)
        + uint(triplet["owner_threshold"], 1)
        + encode_delay(triplet["delay_seconds"])
    )


def encode_logical_key(slots):
    """A logical key: the count of its slots, then each slot's scheme tag and public key."""
    return list_of(
        [uint(SCHEME_TAGS[slot["scheme"]], 1) + from_hex(slot["public_key"]) for slot in slots]
    )


def encode_policy(policy):
    return (
        list_of([encode_logical_key(slots) for slots in policy["keys"]])
        + list_of([encode_triplet(triplet) for triplet in policy["transfer_triplets"]])
        + list_of([encode_triplet(triplet) for triplet in policy["change_policy_triplets"]])
        + optional(policy["guardian"], from_hex)
        + list_of([from_hex(watcher) for watcher in policy["watchers"]])
        + optional(policy["threshold_as_guardian"], lambda threshold: uint(threshold, 1))
        + optional(policy["threshold_as_watcher"], lambda threshold: uint(threshold, 1))
        + uint(policy["delayed_fee_cap"], 16)
    )


def encode_action(action):
    if "transfer" in action:
        transfer = action["transfer"]
        return (
            b"\x00"
            + uint(transfer["triplet_index"], 1)
            + uint(transfer["token_id"], 2)
            + list_of(
                [from_hex(t["recipient"]) + uint(t["amount"], 16) for t in transfer["transfers"]]
            )
        )
    if "change_policy" in action:
        change = action["change_policy"]
        return (
            b"\x01"
            + uint(change["triplet_index"], 1)
            + uint(change["stop_actions"], 1)
            + encode_policy(change["policy"])
        )
    return b"\x02" + encode_delay(action["alert_seconds"])


def encode_body(body):
    metadata = b"" if body["metadata"] is None else from_hex(body["metadata"])
    return (
        uint(body["version"], 1)
        + b"\x00"  # Reserved flags.
        + from_hex(body["sender"])
        + uint(body["nonce"], 8)
        + uint(body["price"], 16)
        + encode_action(body["action"])
        + uint(len(metadata), 2)
        + metadata
    )


def tx_hash(chain_id, encoding):
    """The hash both roles sign: the chain ID comes before the body and is not in it."""
    return ledger_hash(TX_HASH_TAG, chain_id.encode("ascii").ljust(32, b"\0") + encoding)


def address(byte):
    return to_hex(bytes([byte]) * 32)


def slot(scheme, byte):
    return {"scheme": scheme, "public_key": address(byte)}


def triplet(guardian_required, owner_threshold, delay_seconds):
    return {
        "guardian_required": guardian_required,
        "owner_threshold": owner_threshold,
        "delay_seconds": delay_seconds,
    }


def policy(**fields):
    """The rules of an account before its first change, with `fields` in place of its own.

    The initial policy has no fee cap. A stored one has: here 100 STRK.
    """
    result = {
        "keys": [[slot("slh_blake2s_128s", 1)]],
        "transfer_triplets": [triplet(False, 1, 0)],
        "change_policy_triplets": [triplet(False, 1, 0)],
        "guardian": None,
        "watchers": [],
        "threshold_as_guardian": 1,
        "threshold_as_watcher": None,
        "delayed_fee_cap": str(100 * 10**18),
    }
    assert set(fields) <= set(result)
    result.update(fields)
    return result


def transfer(triplet_index, transfers):
    return {"transfer": {"triplet_index": triplet_index, "token_id": STRK, "transfers": transfers}}


def change_policy(triplet_index, proposed_policy, stop_actions=True):
    return {
        "change_policy": {
            "triplet_index": triplet_index,
            "stop_actions": stop_actions,
            "policy": proposed_policy,
        }
    }


def body(action, **fields):
    """A body of `action`. Decimal strings preserve the full range of u64 and u128 in JSON."""
    result = {
        "version": 1,
        "sender": address(0xAA),
        "nonce": "7",
        "price": "2000000000",
        "action": action,
        "metadata": None,
    }
    assert set(fields) <= set(result)
    result.update(fields)
    return result


U64_MAX = 2**64 - 1
U128_MAX = 2**128 - 1
ONE_TRANSFER = transfer(0, [{"recipient": address(1), "amount": str(10**18)}])
GUARDED_POLICY = policy(
    keys=[
        [slot("slh_dsa_sha2_128s", 1)],
        [slot("slh_blake2s_128s", 2), slot("slh_dsa_sha2_128f", 3)],
        [slot("slh_dsa_sha2_128f", 4), slot("slh_blake2s_128f", 5)],
    ],
    transfer_triplets=[triplet(False, 2, 0), triplet(True, 1, 10 * MINUTE)],
    change_policy_triplets=[
        triplet(True, 2, DAY),
        triplet(True, 0, 2 * WEEK),
        triplet(False, 3, 8 * WEEK),
    ],
    guardian=address(0x20),
    watchers=[address(0x10), address(0x11)],
    threshold_as_guardian=None,
    threshold_as_watcher=2,
    delayed_fee_cap="1",
)
# Twelve keys of two slots, six rows for each action, a guardian, six watchers and both
# thresholds: no policy encodes to more bytes.
LARGEST_POLICY = policy(
    keys=[
        [slot("slh_dsa_sha2_128s", index), slot("slh_blake2s_128f", 0x80 + index)]
        for index in range(1, 13)
    ],
    transfer_triplets=[triplet(True, 12 - index, DELAY_SECONDS[index]) for index in range(6)],
    change_policy_triplets=[
        triplet(index % 2 == 1, 1 + index, DELAY_SECONDS[6 + index]) for index in range(6)
    ],
    guardian=address(0x20),
    watchers=[address(index) for index in range(0x11, 0x17)],
    threshold_as_guardian=6,
    threshold_as_watcher=1,
    delayed_fee_cap=str(U128_MAX),
)

# name: (the chain ID, the body).
BODIES = {
    "one_transfer": ("SNL1_DEVNET", body(ONE_TRANSFER)),
    "one_transfer_on_testnet": ("SNL1_TESTNET", body(ONE_TRANSFER)),
    "one_transfer_with_metadata": ("SNL1_DEVNET", body(ONE_TRANSFER, metadata=to_hex(bytes(range(32))))),
    "one_transfer_with_metadata_of_zeros": ("SNL1_DEVNET", body(ONE_TRANSFER, metadata=to_hex(bytes(32)))),
    "sixteen_transfers_by_the_last_row": (
        "A" * 32,
        body(
            transfer(
                5,
                [
                    {"recipient": address(index), "amount": str(U128_MAX + 1 - index)}
                    for index in range(1, 17)
                ],
            ),
            nonce=str(U64_MAX),
            price=str(U128_MAX),
        ),
    ),
    "change_to_the_initial_policy": ("SNL1_DEVNET", body(change_policy(0, policy()))),
    "change_that_keeps_transfers": (
        "SNL1_DEVNET",
        body(change_policy(0, policy(), stop_actions=False)),
    ),
    "change_to_a_zero_fee_cap": ("SNL1_DEVNET", body(change_policy(0, policy(delayed_fee_cap="0")))),
    "change_to_a_guarded_policy": ("SNL1_DEVNET", body(change_policy(2, GUARDED_POLICY))),
    "change_to_the_largest_policy": (
        "SNL1_DEVNET",
        body(change_policy(5, LARGEST_POLICY), metadata=to_hex(bytes([0xFF]) * 32)),
    ),
    "alert_cleared": ("SNL1_DEVNET", body({"alert_seconds": 0})),
    "alert_of_two_hours": ("SNL1_DEVNET", body({"alert_seconds": 2 * HOUR})),
    "alert_of_two_weeks": ("SNL1_DEVNET", body({"alert_seconds": 2 * WEEK})),
}

# Bytes of the largest body: a full policy change with metadata.
MAX_BODY_BYTES = 1184
# Offset of the action in an encoded body: after the version, flags, sender, nonce and price.
ACTION_OFFSET = 1 + 1 + 32 + 8 + 16


def with_byte(data, offset, byte):
    return data[:offset] + bytes([byte]) + data[offset + 1 :]


def change_to(proposed_policy):
    """The encoding of a body that proposes `proposed_policy`, whether or not it is a policy."""
    return encode_body(body(change_policy(0, proposed_policy)))


def undecodable():
    """(name, the bytes, why they do not decode as a body)."""
    transfer_body = encode_body(BODIES["one_transfer"][1])
    change_body = change_to(policy())
    alert_body = encode_body(BODIES["alert_of_two_hours"][1])
    token_offset = ACTION_OFFSET + 2
    row = triplet(False, 1, 0)
    # Offset of the first key's slot count, which its first slot's scheme tag follows: after the
    # action's byte, the triplet index, the byte that cancels transfers and the count of keys.
    # The key is 34 bytes.
    slot_count_offset = ACTION_OFFSET + 4
    return [
        ("unknown_version_0", with_byte(transfer_body, 0, 0), "version 0 is no format"),
        ("unknown_version_2", with_byte(transfer_body, 0, 2), "version 2 is no format"),
        ("missing_flags", transfer_body[:1], "a flags byte must follow the version"),
        ("reserved_flags", with_byte(transfer_body, 1, 1), "all flag bits are reserved"),
        ("reserved_high_flag", with_byte(transfer_body, 1, 128), "the high bit is also reserved"),
        (
            "unknown_action",
            with_byte(transfer_body, ACTION_OFFSET, 3),
            "action byte 3 is no action",
        ),
        (
            "transfer_triplet_index_6",
            with_byte(transfer_body, ACTION_OFFSET + 1, 6),
            "a triplet index is at most 5",
        ),
        (
            "change_policy_triplet_index_6",
            with_byte(change_body, ACTION_OFFSET + 1, 6),
            "a triplet index is at most 5",
        ),
        (
            "change_policy_stop_actions_2",
            with_byte(change_body, ACTION_OFFSET + 2, 2),
            "the byte that cancels transfers is 0 or 1",
        ),
        ("unknown_token", with_byte(transfer_body, token_offset, 1), "only STRK (0) is supported"),
        ("unknown_token_high_byte", with_byte(transfer_body, token_offset + 1, 1), "token ID 256"),
        ("truncated_token", transfer_body[:token_offset + 1], "the token ID takes two bytes"),
        (
            "seventeen_transfers",
            encode_body(body(transfer(0, [
                {"recipient": address(index), "amount": "1"} for index in range(1, 18)
            ]))),
            "a body has at most 16 transfers",
        ),
        ("no_keys", change_to(policy(keys=[])), "a policy has at least one key"),
        (
            "thirteen_keys",
            change_to(
                policy(keys=[[slot("slh_blake2s_128s", index)] for index in range(1, 14)])
            ),
            "a policy has at most 12 keys",
        ),
        (
            "key_with_no_slots",
            change_body[:slot_count_offset] + b"\x00" + change_body[slot_count_offset + 34 :],
            "a key has one or two slots",
        ),
        (
            "key_with_three_slots",
            with_byte(change_body, slot_count_offset, 3),
            "a key has one or two slots",
        ),
        (
            "unknown_scheme_0",
            with_byte(change_body, slot_count_offset + 1, 0),
            "scheme tag 0 is no scheme",
        ),
        (
            "unknown_scheme_5",
            with_byte(change_body, slot_count_offset + 1, 5),
            "scheme tag 5 is no scheme",
        ),
        (
            "key_slots_of_one_hash_function",
            change_to(policy(keys=[[slot("slh_blake2s_128s", 1), slot("slh_blake2s_128f", 2)]])),
            "the two slots of a key use different hash functions",
        ),
        (
            "keys_out_of_order",
            change_to(
                policy(keys=[[slot("slh_blake2s_128s", 2)], [slot("slh_blake2s_128s", 1)]])
            ),
            "keys are in increasing order of their first slot",
        ),
        (
            "slot_in_two_keys",
            change_to(
                policy(
                    keys=[
                        [slot("slh_dsa_sha2_128s", 1), slot("slh_blake2s_128s", 3)],
                        [slot("slh_dsa_sha2_128s", 2), slot("slh_blake2s_128s", 3)],
                    ]
                )
            ),
            "no scheme and public key occur twice in a policy",
        ),
        (
            "no_transfer_triplets",
            change_to(policy(transfer_triplets=[])),
            "each action has at least one triplet",
        ),
        (
            "seven_transfer_triplets",
            change_to(
                policy(transfer_triplets=[triplet(False, 1, DELAY_SECONDS[i]) for i in range(7)])
            ),
            "an action has at most 6 triplets",
        ),
        (
            "seven_change_policy_triplets",
            change_to(
                policy(
                    change_policy_triplets=[
                        triplet(False, 1, DELAY_SECONDS[i]) for i in range(7)
                    ]
                )
            ),
            "an action has at most 6 triplets",
        ),
        (
            "triplet_guardian_byte_2",
            change_to(policy(transfer_triplets=[triplet(2, 1, 0)])),
            "the guardian byte of a triplet is 0 or 1",
        ),
        (
            "triplet_without_signer",
            change_to(policy(transfer_triplets=[triplet(False, 0, 0)])),
            "a triplet with no guardian needs an owner",
        ),
        (
            "triplet_of_thirteen_owners",
            change_to(policy(transfer_triplets=[triplet(False, 13, 0)])),
            "a triplet names at most 12 owners",
        ),
        (
            "unknown_delay_12",
            with_byte(change_body, slot_count_offset + 34 + 3, 12),
            "delay tag 12 is no delay",
        ),
        (
            "transfer_delay_of_two_weeks",
            change_to(policy(transfer_triplets=[triplet(False, 1, 2 * WEEK)])),
            "a transfer's delay is at most one week",
        ),
        (
            "repeated_triplet",
            change_to(policy(change_policy_triplets=[row, triplet(False, 1, DAY), row])),
            "a triplet occurs once in a list",
        ),
        (
            "more_owners_than_keys",
            change_to(policy(change_policy_triplets=[triplet(False, 2, 0)])),
            "a triplet's owner count is at most the number of keys",
        ),
        (
            "guardian_required_but_absent",
            change_to(policy(transfer_triplets=[triplet(True, 1, 0)])),
            "a triplet that requires a guardian needs the policy to name one",
        ),
        (
            "guardian_byte_2",
            # The guardian's byte follows the one key and the two lists of one triplet.
            with_byte(change_body, slot_count_offset + 34 + 8, 2),
            "the guardian's byte is 0 or 1",
        ),
        (
            "seven_watchers",
            change_to(policy(watchers=[address(index) for index in range(1, 8)])),
            "a policy has at most 6 watchers",
        ),
        (
            "watchers_out_of_order",
            change_to(policy(watchers=[address(2), address(1)])),
            "watchers are in increasing order",
        ),
        (
            "repeated_watcher",
            change_to(policy(watchers=[address(1), address(1)])),
            "a watcher occurs once",
        ),
        (
            "threshold_as_guardian_0",
            change_to(policy(threshold_as_guardian=0)),
            "a role's threshold is at least 1",
        ),
        (
            "threshold_as_guardian_7",
            change_to(dict(LARGEST_POLICY, threshold_as_guardian=7)),
            "a guardian may require at most six signatures",
        ),
        (
            "threshold_as_watcher_above_keys",
            change_to(policy(threshold_as_watcher=2)),
            "a role's threshold is at most the number of keys",
        ),
        (
            "zero_fee_cap_with_a_delayed_transfer",
            change_to(
                policy(transfer_triplets=[row, triplet(False, 1, 10 * MINUTE)], delayed_fee_cap="0")
            ),
            "the delayed fee cap is above zero if a transfer triplet has a delay",
        ),
        (
            "zero_fee_cap_with_a_watcher",
            change_to(policy(watchers=[address(1)], delayed_fee_cap="0")),
            "the delayed fee cap is above zero if the policy has a watcher",
        ),
        (
            "unknown_alert_delay_12",
            with_byte(alert_body, ACTION_OFFSET + 1, 12),
            "delay tag 12 is no delay",
        ),
        *[
            (
                f"metadata_length_{length}",
                transfer_body[:-2] + uint(length, 2) + bytes(length),
                "metadata is absent or exactly 32 bytes",
            )
            for length in (1, 31, 33, 256)
        ],
        (
            "metadata_cut_short",
            transfer_body[:-2] + uint(32, 2) + bytes(31),
            "metadata is 32 bytes",
        ),
        ("trailing_byte", transfer_body + b"\x00", "a byte follows the body"),
        ("truncated_metadata_length", transfer_body[:-1], "the metadata length takes two bytes"),
        ("no_metadata_length", transfer_body[:-2], "the body ends before its metadata length"),
        ("empty", b"", "no bytes"),
    ]


def main():
    vectors = []
    for name, (chain_id, fields) in BODIES.items():
        encoding = encode_body(fields)
        vectors.append(
            {
                "name": name,
                "chain_id": chain_id,
                "body": fields,
                "body_encoding": to_hex(encoding),
                "tx_hash": to_hex(tx_hash(chain_id, encoding)),
            }
        )
    largest = encode_body(BODIES["change_to_the_largest_policy"][1])
    assert len(largest) == MAX_BODY_BYTES, len(largest)
    document = {
        "source": "docs/transaction_vectors.py, an implementation apart from "
        "starknet-pq-ledger-core.",
        "vectors": vectors,
        "undecodable": [
            {"name": name, "encoding": to_hex(encoding), "why": why}
            for name, encoding, why in undecodable()
        ],
    }
    print(json.dumps(document, indent=2))


if __name__ == "__main__":
    main()
