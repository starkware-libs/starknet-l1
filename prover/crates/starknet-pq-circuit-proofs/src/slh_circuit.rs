//! SLH-BLAKE2s-128s, SLH-BLAKE2s-128f and SLH-DSA-SHA2-128s verification in the circuit: FIPS 205
//! Algorithm 20 (`slh_verify_internal`) as constraints, under the `starknet_pq_ledger_core::slh_blake2s`
//! instantiation or the SHA2 one of `slh_sha2`, which the builder chooses (`Hashes`).
//!
//! It mirrors `starknet_pq_ledger_core::slh_dsa` function by function, each named after the FIPS 205
//! algorithm it constrains (`fors_pk_from_sig`, `wots_pk_from_sig`, `xmss_pk_from_sig`,
//! `ht_root`), with one change a circuit needs: a circuit has a fixed shape, but a WOTS+ chain
//! runs a number of steps its digit chooses. Each chain therefore runs all w − 1 steps from its
//! signature value, hash addresses `digit` to `digit + 14`, and a multiplexer on the digit's bits
//! picks the value after `w − 1 − digit` of them; the steps past it are unused (`chain`). Under BLAKE2s every
//! hash is the native BLAKE2s gadget over word-aligned inputs, F in one block.
//!
//! At BLAKE2s-128s, about four thousand BLAKE2s compressions per signature: 3,689 F calls, 231 H
//! calls of two blocks, and the WOTS+ and FORS compressions.

use circuits::blake::blake2s_u32s;
use circuits::context::{Context, Var};
use circuits::extract_bits::{combine_bits, extract_bits};
use circuits::ivalue::IValue;
use circuits::ops::{CircuitOps, add, cond_flip_u32, mul, sub};
use circuits::utils::{le_u32s_from_bytes, select_by_index, words_from_bytes};
use circuits::wrappers::{M31Wrapper, U32_N_BITS, U32_N_BYTES, U32Wrapper};
use itertools::zip_eq;
use starknet_pq_ledger_core::hash::domain_prefix;
use starknet_pq_ledger_core::slh_blake2s::{
    ADRS_WORDS, F_TAG, H_MSG_MGF1_TAG, H_MSG_TAG, H_TAG, T_TAG,
};
use starknet_pq_ledger_core::slh_dsa::{
    AdrsType, FAST_128, LEN, LEN1, LEN2, LG_W, N, Params, SMALL_128, W,
};
use starknet_pq_ledger_core::{DIGEST_BYTES, DomainTag};

use crate::byte_wires::{Bit, Byte, Limb, Word, assert_equal_words, half};
use crate::slh_sha2::{self, Sha2Hashes};

/// Words of an n-byte node.
pub const NODE_WORDS: usize = N / U32_N_BYTES;

/// An n-byte node as words.
pub type NodeWords = [Word; NODE_WORDS];

/// A public key in the circuit: PK.seed and PK.root.
pub struct KeyWords {
    pub pk_seed: NodeWords,
    pub pk_root: NodeWords,
}

impl KeyWords {
    /// The two halves, PK.seed and PK.root, of a 32-byte SLH public key's bytes.
    pub fn from_bytes<Value: IValue>(context: &mut Context<Value>, public_key: &[Byte]) -> Self {
        assert_eq!(public_key.len(), 2 * N, "PK.seed || PK.root");
        let all = words_from_bytes(context, public_key);
        Self {
            pk_seed: std::array::from_fn(|index| all[index]),
            pk_root: std::array::from_fn(|index| all[NODE_WORDS + index]),
        }
    }
}

/// Words of the ledger hash's framing of an 8-byte tag: the tag's length, then the tag.
const TAG_PREFIX_WORDS: usize = 3;

/// The tweakable hash functions F, H and T_l of the BLAKE2s instantiation, with their constant
/// prefixes: the circuit's `Blake2sSlh`, under one PK.seed.
struct Blake2sHashes {
    pk_seed: NodeWords,
    f_prefix: [Word; TAG_PREFIX_WORDS],
    h_prefix: [Word; TAG_PREFIX_WORDS],
    t_prefix: [Word; TAG_PREFIX_WORDS],
}

impl Blake2sHashes {
    fn new<Value: IValue>(context: &mut Context<Value>, pk_seed: NodeWords) -> Self {
        Self {
            pk_seed,
            f_prefix: tag_words(context, F_TAG),
            h_prefix: tag_words(context, H_TAG),
            t_prefix: tag_words(context, T_TAG),
        }
    }

    /// `prefix || PK.seed || ADRS || values`, hashed and cut to n bytes.
    fn hash<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        prefix: &[Word],
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        // The FIPS 205 `chain` is a function of this module, so the macro keeps its path.
        let message: Vec<Word> =
            itertools::chain!(prefix, &self.pk_seed, adrs, values.iter().flatten())
                .copied()
                .collect();
        let num_bytes = message.len() * U32_N_BYTES;
        let digest = blake2s_u32s(context, message, num_bytes);
        std::array::from_fn(|index| digest.0[index])
    }
}

/// The hash suite a signature is verified under: the circuit's `SlhHash`, under one PK.seed.
enum Hashes {
    Blake2s(Blake2sHashes),
    Sha2(Sha2Hashes),
}

impl Hashes {
    /// `H_msg(R, PK.seed, PK.root, M)` in words.
    fn h_msg<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        params: &Params,
        randomizer: &NodeWords,
        key: &KeyWords,
        message: &[Byte],
    ) -> Vec<Word> {
        match self {
            Self::Blake2s(_) => h_msg(context, params, randomizer, key, message),
            Self::Sha2(_) => slh_sha2::message_digest(context, params, randomizer, key, message),
        }
    }

    /// `F(PK.seed, ADRS, M1)`: one chain step or one FORS leaf.
    fn f<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        value: &NodeWords,
    ) -> NodeWords {
        match self {
            Self::Blake2s(hashes) => {
                hashes.hash(context, &hashes.f_prefix, adrs, std::slice::from_ref(value))
            }
            Self::Sha2(hashes) => hashes.hash(context, adrs, std::slice::from_ref(value)),
        }
    }

    /// `H(PK.seed, ADRS, M2)`: a tree node from its two children.
    fn h<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        left: &NodeWords,
        right: &NodeWords,
    ) -> NodeWords {
        match self {
            Self::Blake2s(hashes) => hashes.hash(context, &hashes.h_prefix, adrs, &[*left, *right]),
            Self::Sha2(hashes) => hashes.hash(context, adrs, &[*left, *right]),
        }
    }

    /// `T_l(PK.seed, ADRS, M_l)`: compression of l values, a WOTS+ key or the FORS roots.
    fn t<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        match self {
            Self::Blake2s(hashes) => hashes.hash(context, &hashes.t_prefix, adrs, values),
            Self::Sha2(hashes) => hashes.hash(context, adrs, values),
        }
    }
}

/// The ledger hash's framing of `tag`, an 8-byte tag, as constant words.
fn tag_words<Value: IValue>(
    context: &mut Context<Value>,
    tag: DomainTag,
) -> [Word; TAG_PREFIX_WORDS] {
    let prefix: [u8; U32_N_BYTES * TAG_PREFIX_WORDS] = domain_prefix(tag)
        .try_into()
        .expect("8-byte tags frame to three words");
    let words: [u32; TAG_PREFIX_WORDS] = le_u32s_from_bytes(prefix);
    words.map(|word| Word::const_u32(context, word))
}

/// The address words that do not change along a tree: the first word, layer | type << 16, and
/// the tree's two words.
struct TreeAddress {
    first: Word,
    tree: [Word; 2],
}

impl TreeAddress {
    fn new<Value: IValue>(
        context: &mut Context<Value>,
        layer: u16,
        kind: AdrsType,
        tree: [Word; 2],
    ) -> Self {
        let first = Word::const_u32(context, u32::from(layer) | ((kind as u32) << 16));
        Self { first, tree }
    }

    /// The full address with key pair | (chain or height) << 16 as `pair` and the hash address or
    /// tree index as `last`, a limb: the word with a zero high limb.
    fn with(&self, pair: Word, last: Limb) -> [Word; ADRS_WORDS] {
        let [tree_low, tree_high] = self.tree;
        [self.first, tree_low, tree_high, pair, last.into()]
    }

    /// The address of the parent, at `height + 1` and tree index `parent_index`, of a node at
    /// `height` in the FORS tree of the key pair `leaf`.
    fn fors_parent<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        leaf: Limb,
        height: usize,
        parent_index: Limb,
    ) -> [Word; ADRS_WORDS] {
        let parent_height = u16::try_from(height + 1).expect("a tree height fits a limb");
        let parent_height = Limb::const_u16(context, parent_height);
        let pair = Word::from_limbs(context, leaf, parent_height);
        self.with(pair, parent_index)
    }

    /// The address of the parent, at `height + 1` and tree index `parent_index`, of a node at
    /// `height` in an XMSS tree: under the zero key pair, so its pair word is a constant.
    fn xmss_parent<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        height: usize,
        parent_index: Limb,
    ) -> [Word; ADRS_WORDS] {
        let parent_height = u16::try_from(height + 1).expect("a tree height fits a limb");
        let pair = Word::const_u32(context, u32::from(parent_height) << 16);
        self.with(pair, parent_index)
    }
}

/// The tree address of a value given by its bits, least significant first, as two words, low
/// then high.
fn tree_words<Value: IValue>(context: &mut Context<Value>, tree_bits: &[Bit]) -> [Word; 2] {
    let split = tree_bits.len().min(U32_N_BITS);
    [
        Word::from_bits(context, &tree_bits[..split]),
        Word::from_bits(context, &tree_bits[split..]),
    ]
}

/// The index of the parent of the node at `index` whose index's lowest bit is `bit`: `index`
/// shifted right by one, as `(index − bit) · 2⁻¹`, exact since `index − bit` is even. No
/// greater than `index`, so a limb as well.
fn parent_index<Value: IValue>(context: &mut Context<Value>, index: Limb, bit: Bit) -> Limb {
    let even_index = sub(context, *index.raw(), *bit.raw());
    let half = half(context);
    Limb::new_unsafe(mul(context, even_index, half))
}

/// Constrain a BLAKE2s signature under the parameter set fixed when the circuit is built.
/// The witness cannot choose the parameter set.
///
/// # Panics
///
/// The circuit builder must supply [`SMALL_128`] or [`FAST_128`] and a whole signature.
pub fn verify_blake2s_signature<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    key: &KeyWords,
    signature: &[Word],
    message: &[Byte],
) {
    assert!(
        matches!(*params, SMALL_128 | FAST_128),
        "unsupported SLH parameters"
    );
    let hashes = Hashes::Blake2s(Blake2sHashes::new(context, key.pk_seed));
    verify_signature(context, params, key, signature, message, &hashes);
}

/// Constrain an SLH-DSA-SHA2-128s signature over the complete FIPS 205 message.
///
/// # Panics
///
/// The circuit builder must supply exactly one 128s signature.
pub fn verify_sha2_128s_signature<Value: IValue>(
    context: &mut Context<Value>,
    key: &KeyWords,
    signature: &[Word],
    message: &[Byte],
) {
    let hashes = Hashes::Sha2(Sha2Hashes::new(context, &key.pk_seed));
    verify_signature(context, &SMALL_128, key, signature, message, &hashes);
}

/// FIPS 205 Algorithm 20, `slh_verify_internal`, under `hashes`.
fn verify_signature<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    key: &KeyWords,
    signature: &[Word],
    message: &[Byte],
    hashes: &Hashes,
) {
    assert_eq!(
        signature.len(),
        params.signature_bytes() / U32_N_BYTES,
        "a whole signature"
    );
    let (signature, []) = signature.as_chunks::<NODE_WORDS>() else {
        panic!("a signature is a whole number of nodes");
    };
    let [randomizer, rest @ ..] = signature else {
        panic!("a signature starts with its randomizer");
    };
    let (fors_signature, ht_signature) =
        rest.split_at(params.fors_trees * (1 + params.fors_height));

    let digest = hashes.h_msg(context, params, randomizer, key, message);
    let split_digest = split_digest(context, params, &digest);
    let fors_pk = fors_pk_from_sig(context, params, hashes, fors_signature, &split_digest);
    let root = ht_root(
        context,
        params,
        hashes,
        ht_signature,
        &fors_pk,
        &split_digest,
    );
    assert_equal_words(context, &root, &key.pk_root);
}

/// `H_msg(R, PK.seed, PK.root, M)` as `Blake2sSlh::h_msg` computes it, in words, with any unused
/// high bytes of the last word ignored. For 128f, both blocks come from MGF1, including the
/// first 32 bytes. Its seed contains the initial digest, not the full message.
fn h_msg<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    randomizer: &NodeWords,
    key: &KeyWords,
    message: &[Byte],
) -> Vec<Word> {
    // The tag's framing and the three nodes are whole words, so the message starts on a word.
    let prefix = tag_words(context, H_MSG_TAG);
    let message_words = words_from_bytes(context, message);
    // The FIPS 205 `chain` is a function of this module, so the macro keeps its path.
    let input: Vec<Word> = itertools::chain!(
        &prefix,
        randomizer,
        &key.pk_seed,
        &key.pk_root,
        &message_words,
    )
    .copied()
    .collect();
    let num_bytes = (input.len() - message_words.len()) * U32_N_BYTES + message.len();
    let digest = blake2s_u32s(context, input, num_bytes);
    if params.digest_bytes <= DIGEST_BYTES {
        return digest.0.to_vec();
    }

    let prefix = tag_words(context, H_MSG_MGF1_TAG);
    let mut output = Vec::new();
    for counter in (0_u32..).take(params.digest_bytes.div_ceil(DIGEST_BYTES)) {
        // The counter's four big-endian bytes, as BLAKE2s reads a word: little-endian.
        let counter_word = Word::const_u32(context, counter.swap_bytes());
        let block: Vec<Word> = itertools::chain!(
            &prefix,
            randomizer,
            &key.pk_seed,
            &digest.0,
            [&counter_word],
        )
        .copied()
        .collect();
        let num_bytes = block.len() * U32_N_BYTES;
        output.extend(blake2s_u32s(context, block, num_bytes).0);
    }
    output.truncate(params.digest_bytes.div_ceil(U32_N_BYTES));
    output
}

/// What the message digest selects (FIPS 205 Algorithm 20, lines 6 to 9), as bits of the
/// digest's big-endian bit stream, each value least significant bit first: the k FORS leaf
/// indices of a bits each, the bottom tree's index, and the leaf's index in that tree. The
/// counterpart of `slh_dsa::split_digest` and `slh_dsa::fors_indices`.
struct SplitDigest {
    fors_indices: Vec<Vec<Bit>>,
    tree_bits: Vec<Bit>,
    leaf_bits: Vec<Bit>,
}

/// Decomposes `digest`'s words into bits, each constrained, and reads [`SplitDigest`] off them.
fn split_digest<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    digest: &[Word],
) -> SplitDigest {
    let digest_bits: Vec<[Bit; U32_N_BITS]> =
        digest.iter().map(|word| word.bits(context)).collect();
    // Bit `position` of the stream: byte position / 8, from its most significant bit.
    let stream_bit = |position: usize| -> Bit {
        let byte = position / 8;
        let bit_in_word = 8 * (byte % U32_N_BYTES) + 7 - position % 8;
        digest_bits[byte / U32_N_BYTES][bit_in_word]
    };
    // Each FORS index is a run of a bits, read least significant bit first.
    let fors_height = params.fors_height;
    let fors_indices = (0..params.fors_trees)
        .map(|tree_index| {
            (0..fors_height)
                .map(|position| stream_bit(fors_height * tree_index + fors_height - 1 - position))
                .collect()
        })
        .collect();
    // The tree and leaf indices are the low bits of each big-endian byte run. The leaf occupies
    // two bytes for 128s but only one for 128f.
    let tree_height = params.tree_height();
    let tree_end = 8 * (params.md_bytes() + params.tree_index_bytes());
    let tree_bits = (0..params.full_height - tree_height)
        .map(|position| stream_bit(tree_end - 1 - position))
        .collect();
    let leaf_end = tree_end + 8 * params.leaf_index_bytes();
    let leaf_bits = (0..tree_height)
        .map(|position| stream_bit(leaf_end - 1 - position))
        .collect();
    SplitDigest {
        fors_indices,
        tree_bits,
        leaf_bits,
    }
}

/// FIPS 205 Algorithm 17, `fors_pkFromSig`: the root of each FORS tree from its secret value and
/// authentication path in `signature`, then T_k of the roots.
fn fors_pk_from_sig<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    hashes: &Hashes,
    signature: &[NodeWords],
    digest: &SplitDigest,
) -> NodeWords {
    let tree = tree_words(context, &digest.tree_bits);
    let leaf = Limb::from_bits(context, &digest.leaf_bits);
    let tree_address = TreeAddress::new(context, 0, AdrsType::ForsTree, tree);
    // A FORS leaf's index is below k · 2^a, which fits a limb at both parameter sets.
    const _: () = assert!(
        SMALL_128.fors_trees << SMALL_128.fors_height <= 1 << 16
            && FAST_128.fors_trees << FAST_128.fors_height <= 1 << 16
    );
    let roots: Vec<NodeWords> = zip_eq(
        &digest.fors_indices,
        signature.chunks_exact(1 + params.fors_height),
    )
    .enumerate()
    .map(|(tree_index, (index_bits, tree_signature))| {
        let tree_index = u32::try_from(tree_index).expect("a FORS tree index fits a word");
        let [secret, auth @ ..] = tree_signature else {
            panic!("a FORS tree's signature starts with its secret value");
        };
        let base = context.constant((tree_index << params.fors_height).into());
        let offset = combine_bits(context, index_bits);
        // SAFETY: Below k · 2^a, which fits a limb (asserted above).
        let mut index = Limb::new_unsafe(add(context, base, *offset.raw()));
        let adrs = tree_address.with(leaf.into(), index);
        let mut node = hashes.f(context, &adrs, secret);
        for (height, (sibling, bit)) in zip_eq(auth, index_bits).enumerate() {
            let (left, right) = cond_flip_node(context, *bit, &node, sibling);
            index = parent_index(context, index, *bit);
            let adrs = tree_address.fors_parent(context, leaf, height, index);
            node = hashes.h(context, &adrs, &left, &right);
        }
        node
    })
    .collect();
    let roots_address = TreeAddress::new(context, 0, AdrsType::ForsRoots, tree);
    let adrs = roots_address.with(leaf.into(), Limb::const_u16(context, 0));
    hashes.t(context, &adrs, &roots)
}

/// FIPS 205 Algorithm 13, `ht_verify`, returning the root it computes: [`xmss_pk_from_sig`] at
/// each layer from the bottom, each on the root of the layer below.
fn ht_root<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    hashes: &Hashes,
    signature: &[NodeWords],
    message: &NodeWords,
    digest: &SplitDigest,
) -> NodeWords {
    let tree_height = params.tree_height();
    let mut node = *message;
    for (layer, xmss_signature) in signature.chunks_exact(LEN + tree_height).enumerate() {
        let (tree_bits, leaf_bits) = layer_position(params, digest, layer);
        node = xmss_pk_from_sig(
            context,
            hashes,
            layer
                .try_into()
                .expect("the layer index fits the address word's low limb"),
            tree_bits,
            leaf_bits,
            xmss_signature,
            &node,
        );
    }
    node
}

/// The layer-`layer` tree and leaf of the hypertree path `digest` selects, as bits (FIPS 205
/// Algorithms 12 and 13, lines 6 and 7): the bottom tree's and leaf's at layer 0, and above it
/// the bottom tree's index with its low h' · (layer − 1) bits dropped, split into the leaf, its
/// next h' bits, and the tree, the bits above them.
fn layer_position<'digest>(
    params: &Params,
    digest: &'digest SplitDigest,
    layer: usize,
) -> (&'digest [Bit], &'digest [Bit]) {
    if layer == 0 {
        return (&digest.tree_bits, &digest.leaf_bits);
    }
    let leaf_start = params.tree_height() * (layer - 1);
    let leaf_end = leaf_start + params.tree_height();
    (
        &digest.tree_bits[leaf_end..],
        &digest.tree_bits[leaf_start..leaf_end],
    )
}

/// FIPS 205 Algorithm 11, `xmss_pkFromSig`: the root of the XMSS tree at `layer` and `tree_bits`
/// from the WOTS+ signature of `message` under its leaf `leaf_bits` and the authentication path
/// to the root, both in `signature`.
fn xmss_pk_from_sig<Value: IValue>(
    context: &mut Context<Value>,
    hashes: &Hashes,
    layer: u16,
    tree_bits: &[Bit],
    leaf_bits: &[Bit],
    signature: &[NodeWords],
    message: &NodeWords,
) -> NodeWords {
    let tree = tree_words(context, tree_bits);
    let leaf = Limb::from_bits(context, leaf_bits);
    let (wots_signature, auth) = signature.split_at(LEN);
    let mut node = wots_pk_from_sig(context, hashes, layer, tree, leaf, wots_signature, message);
    let tree_address = TreeAddress::new(context, layer, AdrsType::Tree, tree);
    let mut index = leaf;
    for (height, (sibling, bit)) in zip_eq(auth, leaf_bits).enumerate() {
        let (left, right) = cond_flip_node(context, *bit, &node, sibling);
        index = parent_index(context, index, *bit);
        let adrs = tree_address.xmss_parent(context, height, index);
        node = hashes.h(context, &adrs, &left, &right);
    }
    node
}

/// FIPS 205 Algorithm 8, `wots_pkFromSig`: every chain of `signature` run to its end under key
/// pair `leaf` of the tree, then T_len of the ends.
fn wots_pk_from_sig<Value: IValue>(
    context: &mut Context<Value>,
    hashes: &Hashes,
    layer: u16,
    tree: [Word; 2],
    leaf: Limb,
    signature: &[NodeWords],
    message: &NodeWords,
) -> NodeWords {
    let digits = wots_digits(context, message);
    let chain_address = TreeAddress::new(context, layer, AdrsType::WotsHash, tree);
    let ends: Vec<NodeWords> = zip_eq(&digits, signature)
        .enumerate()
        .map(|(chain_index, (digit, value))| {
            let chain_constant = Limb::const_u16(
                context,
                chain_index.try_into().expect("a chain index fits a limb"),
            );
            let pair = Word::from_limbs(context, leaf, chain_constant);
            chain(context, hashes, &chain_address, pair, digit, value)
        })
        .collect();
    let pk_address = TreeAddress::new(context, layer, AdrsType::WotsPk, tree);
    let adrs = pk_address.with(leaf.into(), Limb::const_u16(context, 0));
    hashes.t(context, &adrs, &ends)
}

/// FIPS 205 Algorithm 5, `chain`, from `value` at hash address `digit` for w − 1 − `digit` steps,
/// as a circuit runs it: all w − 1 steps, at hash addresses `digit` to `digit + w − 2`, then the
/// value after as many of them as the digit says ([`select_chain_end`]).
fn chain<Value: IValue>(
    context: &mut Context<Value>,
    hashes: &Hashes,
    chain_address: &TreeAddress,
    pair: Word,
    digit: &Digit,
    value: &NodeWords,
) -> NodeWords {
    let mut values = Vec::with_capacity(W);
    values.push(*value);
    for step in 0..W - 1 {
        let step_constant = context.constant(step.into());
        // SAFETY: A digit below w and a step below w − 1 sum to under 2w.
        let hash_address = Limb::new_unsafe(add(context, *digit.value.raw(), step_constant));
        let adrs = chain_address.with(pair, hash_address);
        let next = hashes.f(context, &adrs, &values[step]);
        values.push(next);
    }
    select_chain_end(context, &digit.bits, &values)
}

/// `(node, sibling)` if `node_is_right` is 0, `(sibling, node)` if it is 1: the children in order.
fn cond_flip_node<Value: IValue>(
    context: &mut Context<Value>,
    node_is_right: Bit,
    node: &NodeWords,
    sibling: &NodeWords,
) -> (NodeWords, NodeWords) {
    let mut left = *node;
    let mut right = *sibling;
    for index in 0..NODE_WORDS {
        (left[index], right[index]) =
            cond_flip_u32(context, *node_is_right.raw(), node[index], sibling[index]);
    }
    (left, right)
}

/// A WOTS+ digit: a value below w, and its lg_w bits, least significant first, which constrain
/// it there.
struct Digit {
    value: M31Wrapper<Var>,
    bits: [Bit; LG_W],
}

impl Digit {
    /// The digit with `bits`, least significant first, as `combine_bits` sums them.
    fn from_bits<Value: IValue>(context: &mut Context<Value>, bits: &[Bit]) -> Self {
        Self {
            value: combine_bits(context, bits),
            bits: bits.try_into().expect("a digit has lg_w bits"),
        }
    }
}

/// Bits of the WOTS+ checksum: its len2 base-w digits (FIPS 205 Algorithm 7, line 7).
const CHECKSUM_BITS: u32 = 12;
const _: () = assert!(CHECKSUM_BITS as usize == LEN2 * LG_W);

/// The len WOTS+ digits of `message`: its 32 nibbles, high nibble of each byte first, then the
/// three nibbles of its checksum (FIPS 205 Algorithm 8, lines 1 to 9).
fn wots_digits<Value: IValue>(context: &mut Context<Value>, message: &NodeWords) -> [Digit; LEN] {
    let mut digits = Vec::with_capacity(LEN);
    for word in message {
        // A word is four little-endian bytes; each byte is its high nibble, then its low one.
        for byte in word.bits(context).as_chunks::<8>().0 {
            digits.push(Digit::from_bits(context, &byte[LG_W..]));
            digits.push(Digit::from_bits(context, &byte[..LG_W]));
        }
    }
    // checksum = Σ (w − 1 − digit) = len1 · (w − 1) − Σ digit, at most 480: its 12 bits, as three
    // big-endian nibbles, are the checksum digits (the shift by 4 drops a zero nibble).
    let mut checksum = M31Wrapper::const_from_u32(
        context,
        (LEN1 * (W - 1))
            .try_into()
            .expect("the checksum's bound fits a word"),
    );
    for digit in &digits {
        checksum = M31Wrapper::sub(context, checksum, digit.value);
    }
    let checksum_bits = extract_bits(context, &checksum, CHECKSUM_BITS);
    for nibble in (0..LEN2).rev() {
        digits.push(Digit::from_bits(
            context,
            &checksum_bits[LG_W * nibble..LG_W * (nibble + 1)],
        ));
    }
    digits
        .try_into()
        .unwrap_or_else(|_| panic!("len1 digits of the message and len2 of the checksum"))
}

/// The chain end among `values`, the chain after 0 to w − 1 steps: the one after w − 1 − digit
/// steps, for the digit with `digit_bits`. A multiplexer on the bits over the values in reverse
/// order, so the digit indexes the value after w − 1 − digit steps.
fn select_chain_end<Value: IValue>(
    context: &mut Context<Value>,
    digit_bits: &[Bit; LG_W],
    values: &[NodeWords],
) -> NodeWords {
    assert_eq!(values.len(), W, "the chain after 0 to w − 1 steps");
    let index_bits = digit_bits.map(|bit| *bit.raw());
    std::array::from_fn(|word_index| {
        let word_values: Vec<Var> = values
            .iter()
            .rev()
            .map(|value| *value[word_index].raw())
            .collect();
        U32Wrapper::new_unsafe(select_by_index(context, &word_values, &index_bits))
    })
}

#[cfg(test)]
#[path = "slh_circuit_test.rs"]
mod slh_circuit_test;
