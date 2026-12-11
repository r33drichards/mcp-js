import { Buffer as __nodeBuffer } from 'node:buffer';
const __uncurry = (fn) => (thisArg, ...args) => fn.apply(thisArg, args);

const primordials = {
  Array: Array,
  ArrayIsArray: Array.isArray,
  Int8Array: Int8Array,
  MathAbs: Math.abs,
  NumberIsFinite: Number.isFinite,
  NumberPrototypeToString: __uncurry(Number.prototype.toString),
  ObjectKeys: Object.keys,
  String: String,
  StringPrototypeCharCodeAt: __uncurry(String.prototype.charCodeAt),
  StringPrototypeSlice: __uncurry(String.prototype.slice),
  StringPrototypeToUpperCase: __uncurry(String.prototype.toUpperCase),
};

const __internalCache = new Map();
function __req(id) {
    if (__internalCache.has(id)) return __internalCache.get(id);
    const factory = __internalModules[id];
    if (!factory) throw new Error('Cannot find module: ' + id);
    const mod = { exports: {} };
    __internalCache.set(id, mod.exports);
    const result = factory(mod, __req);
    if (result !== undefined) {
        __internalCache.set(id, result);
        return result;
    }
    __internalCache.set(id, mod.exports);
    return mod.exports;
}
const __internalModules = {
    'internal/validators': function () {
        const { ERR_INVALID_ARG_TYPE, ERR_OUT_OF_RANGE } = __req('internal/errors').codes;
        function validateString(value, name) {
            if (typeof value !== 'string') throw new ERR_INVALID_ARG_TYPE(name, 'string', value);
        }
        function validateObject(value, name) {
            if (value === null || typeof value !== 'object' || Array.isArray(value)) {
                throw new ERR_INVALID_ARG_TYPE(name, 'object', value);
            }
        }
        function validateFunction(value, name) {
            if (typeof value !== 'function') throw new ERR_INVALID_ARG_TYPE(name, 'function', value);
        }
        function validateBoolean(value, name) {
            if (typeof value !== 'boolean') throw new ERR_INVALID_ARG_TYPE(name, 'boolean', value);
        }
        function validateNumber(value, name, min, max) {
            if (typeof value !== 'number') throw new ERR_INVALID_ARG_TYPE(name, 'number', value);
            if ((min !== undefined && value < min) || (max !== undefined && value > max) ||
                Number.isNaN(value)) {
                throw new ERR_OUT_OF_RANGE(name, `${min !== undefined ? `>= ${min}` : ''}${max !== undefined ? ` && <= ${max}` : ''}`, value);
            }
        }
        function validateInteger(value, name, min = Number.MIN_SAFE_INTEGER, max = Number.MAX_SAFE_INTEGER) {
            if (typeof value !== 'number') throw new ERR_INVALID_ARG_TYPE(name, 'number', value);
            if (!Number.isInteger(value)) throw new ERR_OUT_OF_RANGE(name, 'an integer', value);
            if (value < min || value > max) throw new ERR_OUT_OF_RANGE(name, `>= ${min} && <= ${max}`, value);
        }
        function validateAbortSignal(signal, name) {
            if (signal !== undefined &&
                (signal === null || typeof signal !== 'object' || !('aborted' in signal))) {
                throw new ERR_INVALID_ARG_TYPE(name, 'AbortSignal', signal);
            }
        }
        return {
            validateString, validateObject, validateFunction, validateBoolean,
            validateNumber, validateInteger, validateAbortSignal,
        };
    },
    'internal/errors': function () {
        function determineSpecificType(value) {
            if (value === null) return 'null';
            if (value === undefined) return 'undefined';
            if (typeof value === 'function') return 'function ' + (value.name || '(anonymous)');
            if (typeof value === 'object') {
                return value.constructor && value.constructor.name
                    ? 'an instance of ' + value.constructor.name : 'an object';
            }
            let printed = typeof value === 'string'
                ? "'" + value + "'" : String(value);
            if (printed.length > 28) printed = printed.slice(0, 25) + '...';
            return `type ${typeof value} (${printed})`;
        }
        function makeCode(code, defaultBase, format) {
            const Base = defaultBase;
            class NodeError extends Base {
                constructor(...args) {
                    super(format(...args));
                    this.code = code;
                }
                get ['constructor']() { return Base; }
                toString() { return `${this.name} [${code}]: ${this.message}`; }
            }
            Object.defineProperty(NodeError.prototype, 'name', {
                value: Base.name, writable: true, configurable: true,
            });
            return NodeError;
        }
        const codes = {
            ERR_INVALID_ARG_TYPE: makeCode('ERR_INVALID_ARG_TYPE', TypeError, (name, expected, actual) => {
                const list = Array.isArray(expected) ? expected : [expected];
                const types = list.filter((t) => /^[a-z]/.test(String(t)));
                const instances = list.filter((t) => /^[A-Z]/.test(String(t)));
                const parts = [];
                if (types.length) parts.push(`of type ${types.join(' or ')}`);
                if (instances.length) parts.push(`an instance of ${instances.join(' or ')}`);
                return `The "${name}" argument must be ${parts.join(' or ')}. Received ${determineSpecificType(actual)}`;
            }),
            ERR_INVALID_ARG_VALUE: makeCode('ERR_INVALID_ARG_VALUE', TypeError, (name, value, reason = 'is invalid') => {
                return `The argument '${name}' ${reason}. Received ${determineSpecificType(value)}`;
            }),
            ERR_OUT_OF_RANGE: makeCode('ERR_OUT_OF_RANGE', RangeError, (name, range, actual) => {
                return `The value of "${name}" is out of range. It must be ${range}. Received ${actual}`;
            }),
            ERR_INVALID_THIS: makeCode('ERR_INVALID_THIS', TypeError, (type) => `Value of "this" must be of type ${type}`),
            ERR_UNHANDLED_ERROR: makeCode('ERR_UNHANDLED_ERROR', Error, (err) => {
                return err === undefined ? "Unhandled error." : `Unhandled error. (${err})`;
            }),
            ERR_INVALID_URI: makeCode('ERR_INVALID_URI', URIError, () => 'URI malformed'),
        };
        class AbortError extends Error {
            constructor(message = 'The operation was aborted', options = undefined) {
                super(message, options);
                this.code = 'ABORT_ERR';
                this.name = 'AbortError';
            }
        }
        function genericNodeError(message, options) {
            const err = new Error(message);
            if (options) Object.assign(err, options);
            return err;
        }
        return {
            codes, AbortError, genericNodeError,
            kEnhanceStackBeforeInspector: Symbol('kEnhanceStackBeforeInspector'),
        };
    },
    'internal/util': function () {
        return {
            getLazy(init) {
                let called = false, value;
                return () => {
                    if (!called) { called = true; value = init(); }
                    return value;
                };
            },
            emitExperimentalWarning() {},
            isWindows: false,
            isMacOS: false,
            SymbolDispose: Symbol.dispose || Symbol.for('nodejs.dispose'),
            kEmptyObject: Object.freeze({ __proto__: null }),
            spliceOne(list, index) {
                for (; index + 1 < list.length; index++) list[index] = list[index + 1];
                list.pop();
            },
        };
    },
    'internal/util/inspect': function () {
        return {
            inspect: function inspect(value) {
                if (value !== null && typeof value === 'object') {
                    const custom = value[Symbol.for('nodejs.util.inspect.custom')];
                    if (typeof custom === 'function') {
                        const res = custom.call(value, 2, {});
                        return typeof res === 'string' ? res : inspect(res);
                    }
                }
                try {
                    if (typeof value === 'string') {
                        return "'" + value.replace(/\\/g, '\\\\').replace(/'/g, "\\'") + "'";
                    }
                    if (value === null || typeof value !== 'object') return String(value);
                    if (value instanceof Error) return value.stack || String(value);
                    if (Array.isArray(value)) {
                        return '[ ' + value.map(inspect).join(', ') + ' ]';
                    }
                    const props = Object.keys(value).map((k) => k + ': ' + inspect(value[k]));
                    return props.length ? '{ ' + props.join(', ') + ' }' : '{}';
                } catch { return String(value); }
            },
            identicalSequenceRange() { return { len: 0, offset: 0 }; },
        };
    },
    'internal/events/abort_listener': function () {
        const { SymbolDispose } = __req('internal/util');
        return {
            addAbortListener(signal, listener) {
                if (signal.aborted) {
                    queueMicrotask(() => listener());
                } else {
                    signal.addEventListener('abort', listener, { once: true });
                }
                return {
                    [SymbolDispose]() {
                        try { signal.removeEventListener('abort', listener); } catch {}
                    },
                };
            },
        };
    },
    'internal/event_target': function () {
        return {
            isEventTarget(value) {
                return value != null && typeof value.addEventListener === 'function' &&
                    typeof value.dispatchEvent === 'function' &&
                    typeof value.emit !== 'function';
            },
            kEvents: Symbol('kEvents'),
            kResistStopPropagation: Symbol('kResistStopPropagation'),
        };
    },
    'internal/events/symbols': function () {
        return { kFirstEventParam: Symbol('kFirstEventParam') };
    },
    'async_hooks': function () {
        return {
            AsyncResource: class AsyncResource {
                constructor() {}
                runInAsyncScope(fn, thisArg, ...args) { return fn.apply(thisArg, args); }
                emitDestroy() { return this; }
            },
        };
    },
    'internal/deps/minimatch/index': function () {
        throw new Error('path.matchesGlob is not supported in this runtime');
    },
};

__internalModules['internal/querystring'] = function (module, require) {
'use strict';
'use strict';

const {
  Array,
  Int8Array,
  NumberPrototypeToString,
  StringPrototypeCharCodeAt,
  StringPrototypeSlice,
  StringPrototypeToUpperCase,
} = primordials;

const { ERR_INVALID_URI } = require('internal/errors').codes;

const hexTable = new Array(256);
for (let i = 0; i < 256; ++i)
  hexTable[i] = '%' +
                StringPrototypeToUpperCase((i < 16 ? '0' : '') +
                                           NumberPrototypeToString(i, 16));

const isHexTable = new Int8Array([
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0,
  0, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
]);

function encodeStr(str, noEscapeTable, hexTable) {
  const len = str.length;
  if (len === 0)
    return '';

  let out = '';
  let lastPos = 0;
  let i = 0;

  outer:
  for (; i < len; i++) {
    let c = StringPrototypeCharCodeAt(str, i);

    while (c < 0x80) {
      if (noEscapeTable[c] !== 1) {
        if (lastPos < i)
          out += StringPrototypeSlice(str, lastPos, i);
        lastPos = i + 1;
        out += hexTable[c];
      }

      if (++i === len)
        break outer;

      c = StringPrototypeCharCodeAt(str, i);
    }

    if (lastPos < i)
      out += StringPrototypeSlice(str, lastPos, i);

    if (c < 0x800) {
      lastPos = i + 1;
      out += hexTable[0xC0 | (c >> 6)] +
             hexTable[0x80 | (c & 0x3F)];
      continue;
    }
    if (c < 0xD800 || c >= 0xE000) {
      lastPos = i + 1;
      out += hexTable[0xE0 | (c >> 12)] +
             hexTable[0x80 | ((c >> 6) & 0x3F)] +
             hexTable[0x80 | (c & 0x3F)];
      continue;
    }
    ++i;

    if (i >= len)
      throw new ERR_INVALID_URI();

    const c2 = StringPrototypeCharCodeAt(str, i) & 0x3FF;

    lastPos = i + 1;
    c = 0x10000 + (((c & 0x3FF) << 10) | c2);
    out += hexTable[0xF0 | (c >> 18)] +
           hexTable[0x80 | ((c >> 12) & 0x3F)] +
           hexTable[0x80 | ((c >> 6) & 0x3F)] +
           hexTable[0x80 | (c & 0x3F)];
  }
  if (lastPos === 0)
    return str;
  if (lastPos < len)
    return out + StringPrototypeSlice(str, lastPos);
  return out;
}

module.exports = {
  encodeStr,
  hexTable,
  isHexTable,
};

return module.exports;
};
__internalModules['buffer'] = function () { return { Buffer: __nodeBuffer }; };



const __module = { exports: {} };
(function (module, exports, require) {
'use strict';


'use strict';

const {
  Array,
  ArrayIsArray,
  Int8Array,
  MathAbs,
  NumberIsFinite,
  ObjectKeys,
  String,
  StringPrototypeCharCodeAt,
  StringPrototypeSlice,
  decodeURIComponent,
} = primordials;

const { Buffer } = require('buffer');
const {
  encodeStr,
  hexTable,
  isHexTable,
} = require('internal/querystring');
const QueryString = module.exports = {
  unescapeBuffer,
  unescape: qsUnescape,

  escape: qsEscape,

  stringify,
  encode: stringify,

  parse,
  decode: parse,
};

const unhexTable = new Int8Array([
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  +0, +1, +2, +3, +4, +5, +6, +7, +8, +9, -1, -1, -1, -1, -1, -1,
  -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
  -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
]);
function unescapeBuffer(s, decodeSpaces) {
  const out = Buffer.allocUnsafe(s.length);
  let index = 0;
  let outIndex = 0;
  let currentChar;
  let nextChar;
  let hexHigh;
  let hexLow;
  const maxLength = s.length - 2;
  let hasHex = false;
  while (index < s.length) {
    currentChar = StringPrototypeCharCodeAt(s, index);
    if (currentChar === 43   && decodeSpaces) {
      out[outIndex++] = 32;
      index++;
      continue;
    }
    if (currentChar === 37   && index < maxLength) {
      currentChar = StringPrototypeCharCodeAt(s, ++index);
      hexHigh = unhexTable[currentChar];
      if (!(hexHigh >= 0)) {
        out[outIndex++] = 37;
        continue;
      } else {
        nextChar = StringPrototypeCharCodeAt(s, ++index);
        hexLow = unhexTable[nextChar];
        if (!(hexLow >= 0)) {
          out[outIndex++] = 37;
          index--;
        } else {
          hasHex = true;
          currentChar = hexHigh * 16 + hexLow;
        }
      }
    }
    out[outIndex++] = currentChar;
    index++;
  }
  return hasHex ? out.slice(0, outIndex) : out;
}

function qsUnescape(s, decodeSpaces) {
  try {
    return decodeURIComponent(s);
  } catch {
    return QueryString.unescapeBuffer(s, decodeSpaces).toString();
  }
}


const noEscape = new Int8Array([
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 1, 0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 1, 1, 0,
  1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0,
  0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
  1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1,
  0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
  1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 1, 0,
]);

function qsEscape(str) {
  if (typeof str !== 'string') {
    if (typeof str === 'object')
      str = String(str);
    else
      str += '';
  }

  return encodeStr(str, noEscape, hexTable);
}

function stringifyPrimitive(v) {
  if (typeof v === 'string')
    return v;
  if (typeof v === 'number' && NumberIsFinite(v))
    return '' + v;
  if (typeof v === 'bigint')
    return '' + v;
  if (typeof v === 'boolean')
    return v ? 'true' : 'false';
  return '';
}

function encodeStringified(v, encode) {
  if (typeof v === 'string')
    return (v.length ? encode(v) : '');
  if (typeof v === 'number' && NumberIsFinite(v)) {
    return (MathAbs(v) < 1e21 ? '' + v : encode('' + v));
  }
  if (typeof v === 'bigint')
    return '' + v;
  if (typeof v === 'boolean')
    return v ? 'true' : 'false';
  return '';
}

function encodeStringifiedCustom(v, encode) {
  return encode(stringifyPrimitive(v));
}

function stringify(obj, sep, eq, options) {
  sep ||= '&';
  eq ||= '=';

  let encode = QueryString.escape;
  if (options && typeof options.encodeURIComponent === 'function') {
    encode = options.encodeURIComponent;
  }
  const convert =
    (encode === qsEscape ? encodeStringified : encodeStringifiedCustom);

  if (obj !== null && typeof obj === 'object') {
    const keys = ObjectKeys(obj);
    const len = keys.length;
    let fields = '';
    for (let i = 0; i < len; ++i) {
      const k = keys[i];
      const v = obj[k];
      let ks = convert(k, encode);
      ks += eq;

      if (ArrayIsArray(v)) {
        const vlen = v.length;
        if (vlen === 0) continue;
        if (fields)
          fields += sep;
        for (let j = 0; j < vlen; ++j) {
          if (j)
            fields += sep;
          fields += ks;
          fields += convert(v[j], encode);
        }
      } else {
        if (fields)
          fields += sep;
        fields += ks;
        fields += convert(v, encode);
      }
    }
    return fields;
  }
  return '';
}

function charCodes(str) {
  if (str.length === 0) return [];
  if (str.length === 1) return [StringPrototypeCharCodeAt(str, 0)];
  const ret = new Array(str.length);
  for (let i = 0; i < str.length; ++i)
    ret[i] = StringPrototypeCharCodeAt(str, i);
  return ret;
}
const defSepCodes = [38];
const defEqCodes = [61];

function addKeyVal(obj, key, value, keyEncoded, valEncoded, decode) {
  if (key.length > 0 && keyEncoded)
    key = decodeStr(key, decode);
  if (value.length > 0 && valEncoded)
    value = decodeStr(value, decode);

  if (obj[key] === undefined) {
    obj[key] = value;
  } else {
    const curValue = obj[key];
    if (curValue.pop)
      curValue[curValue.length] = value;
    else
      obj[key] = [curValue, value];
  }
}

function parse(qs, sep, eq, options) {
  const obj = { __proto__: null };

  if (typeof qs !== 'string' || qs.length === 0) {
    return obj;
  }

  const sepCodes = (!sep ? defSepCodes : charCodes(String(sep)));
  const eqCodes = (!eq ? defEqCodes : charCodes(String(eq)));
  const sepLen = sepCodes.length;
  const eqLen = eqCodes.length;

  let pairs = 1000;
  if (options && typeof options.maxKeys === 'number') {
    pairs = (options.maxKeys > 0 ? options.maxKeys : -1);
  }

  let decode = QueryString.unescape;
  if (options && typeof options.decodeURIComponent === 'function') {
    decode = options.decodeURIComponent;
  }
  const customDecode = (decode !== qsUnescape);

  let lastPos = 0;
  let sepIdx = 0;
  let eqIdx = 0;
  let key = '';
  let value = '';
  let keyEncoded = customDecode;
  let valEncoded = customDecode;
  const plusChar = (customDecode ? '%20' : ' ');
  let encodeCheck = 0;
  for (let i = 0; i < qs.length; ++i) {
    const code = StringPrototypeCharCodeAt(qs, i);

    if (code === sepCodes[sepIdx]) {
      if (++sepIdx === sepLen) {
        const end = i - sepIdx + 1;
        if (eqIdx < eqLen) {
          if (lastPos < end) {
            key += StringPrototypeSlice(qs, lastPos, end);
          } else if (key.length === 0) {
            if (--pairs === 0)
              return obj;
            lastPos = i + 1;
            sepIdx = eqIdx = 0;
            continue;
          }
        } else if (lastPos < end) {
          value += StringPrototypeSlice(qs, lastPos, end);
        }

        addKeyVal(obj, key, value, keyEncoded, valEncoded, decode);

        if (--pairs === 0)
          return obj;
        keyEncoded = valEncoded = customDecode;
        key = value = '';
        encodeCheck = 0;
        lastPos = i + 1;
        sepIdx = eqIdx = 0;
      }
    } else {
      sepIdx = 0;
      if (eqIdx < eqLen) {
        if (code === eqCodes[eqIdx]) {
          if (++eqIdx === eqLen) {
            const end = i - eqIdx + 1;
            if (lastPos < end)
              key += StringPrototypeSlice(qs, lastPos, end);
            encodeCheck = 0;
            lastPos = i + 1;
          }
          continue;
        } else {
          eqIdx = 0;
          if (!keyEncoded) {
            if (code === 37 ) {
              encodeCheck = 1;
              continue;
            } else if (encodeCheck > 0) {
              if (isHexTable[code] === 1) {
                if (++encodeCheck === 3)
                  keyEncoded = true;
                continue;
              } else {
                encodeCheck = 0;
              }
            }
          }
        }
        if (code === 43 ) {
          if (lastPos < i)
            key += StringPrototypeSlice(qs, lastPos, i);
          key += plusChar;
          lastPos = i + 1;
          continue;
        }
      }
      if (code === 43 ) {
        if (lastPos < i)
          value += StringPrototypeSlice(qs, lastPos, i);
        value += plusChar;
        lastPos = i + 1;
      } else if (!valEncoded) {
        if (code === 37 ) {
          encodeCheck = 1;
        } else if (encodeCheck > 0) {
          if (isHexTable[code] === 1) {
            if (++encodeCheck === 3)
              valEncoded = true;
          } else {
            encodeCheck = 0;
          }
        }
      }
    }
  }

  if (lastPos < qs.length) {
    if (eqIdx < eqLen)
      key += StringPrototypeSlice(qs, lastPos);
    else if (sepIdx < sepLen)
      value += StringPrototypeSlice(qs, lastPos);
  } else if (eqIdx === 0 && key.length === 0) {
    return obj;
  }

  addKeyVal(obj, key, value, keyEncoded, valEncoded, decode);

  return obj;
}


function decodeStr(s, decoder) {
  try {
    return decoder(s);
  } catch {
    return QueryString.unescape(s, true);
  }
}

})(__module, __module.exports, __req);
const __exports = __module.exports;
export default __exports;
export const {
  decode, encode, escape, parse, stringify, unescape, unescapeBuffer,
} = __exports;
