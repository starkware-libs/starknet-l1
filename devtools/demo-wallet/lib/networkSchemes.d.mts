/** The display names of all signature schemes, in wire order. */
export const ALL_SCHEMES: readonly string[];
/** The wire tag of the scheme the node names `wireName`, or undefined for a name the wallet does not know. */
export function schemeTag(wireName: unknown): number | undefined;
/** The wire tag of a signer display name. */
export function signerTag(name: string): number;
/** The display name of the scheme of wire tag `tag`, or undefined for a tag the wallet does not know. */
export function schemeName(tag: number): string | undefined;
/** Backup schemes of a different hash family from the primary. */
export function backupSchemes(primary: string): string[];
