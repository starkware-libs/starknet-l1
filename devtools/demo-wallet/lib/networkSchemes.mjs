// The signature schemes by wire tag: as the node names them, and as the signer does.
// The signer derives funded accounts by position in the node's list. Never sort or
// discard unknown names since either would change the derivation indices.
const wireNames = [undefined, "slh_dsa_sha2_128s", "slh_blake2s_128s", "slh_blake2s_128f", "slh_dsa_sha2_128f"];
const names = [undefined, "SLH-DSA-SHA2-128s", "SLH-BLAKE2s-128s", "SLH-BLAKE2s-128f", "SLH-DSA-SHA2-128f"];

export function schemeTag(wireName) {
  const tag = wireNames.indexOf(wireName);
  return tag > 0 ? tag : undefined;
}

export function signerTag(name) {
  const tag = names.indexOf(name);
  if (tag <= 0) throw new Error("Unknown signing scheme.");
  return tag;
}

export function schemeName(tag) {
  return Number.isInteger(tag) && tag > 0 ? names[tag] : undefined;
}

export function networkSchemes(wireNameList) {
  if (!Array.isArray(wireNameList) || wireNameList.length === 0 || wireNameList.length >= names.length) return undefined;
  const schemes = [];
  let previous = 0;
  for (const wireName of wireNameList) {
    const tag = schemeTag(wireName);
    if (tag === undefined || tag <= previous) return undefined;
    schemes.push(names[tag]);
    previous = tag;
  }
  return schemes;
}

// Only one slot needs to be enabled now. The backup must use another hash family.
export function backupSchemes(primary) {
  switch (names.indexOf(primary)) {
    case 1:
    case 4:
      return [names[2], names[3]];
    case 2:
    case 3:
      return [names[1], names[4]];
    default:
      return [];
  }
}
