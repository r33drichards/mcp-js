// Match the native node:assert/strict alias without linking its full registry.
import { strict } from 'node:assert';
export default strict;
export const {
    ok, equal, notEqual, strictEqual, notStrictEqual, deepEqual, notDeepEqual,
    deepStrictEqual, notDeepStrictEqual, match, doesNotMatch, throws, rejects,
    doesNotThrow, doesNotReject, fail, ifError, AssertionError,
} = strict;
