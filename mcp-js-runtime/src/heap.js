// Save data reachable from new global properties, never the host bindings,
// executable code or the JS stack. Nodes have stable indices, so cycles and
// shared backing buffers survive without recursive reads or source replay.
(function heap(restoreText) {
    'use strict';
    const root = globalThis;
    const { ownKeys } = Reflect;
    const { getOwnPropertyDescriptor: descriptor, getPrototypeOf: prototype,
        setPrototypeOf, hasOwn, is, isExtensible } = Object;
    const { stringify } = JSON;
    const { isFinite } = Number;
    const { isArray } = Array;
    const baseline = new Set(ownKeys(root));
    const reserved = baseline.has.bind(baseline);
    const call = fn => Function.call.bind(fn);
    const getter = (proto, key) => call(descriptor(proto, key).get);
    const get = call(Map.prototype.get), set = call(Map.prototype.set);
    const eachMap = call(Map.prototype.forEach), eachSet = call(Set.prototype.forEach);
    const Table = Map, Bytes = Uint8Array, Invalid = TypeError, text = String;
    // All encoded arrays lack a prototype. A script cannot inject a toJSON
    // hook or an inherited index setter into the snapshot format.
    const list = (...items) => setPrototypeOf(items, null);
    const require = (ok, reason = 'invalid data') => {
        if (!ok) throw new Invalid('QuickJS heap: ' + reason);
    };
    const maxBytes = 256 * 1024, maxNodes = 4096;

    // Install codecs while intrinsics are pristine. Only this fixed table
    // selects constructors on restore, never an arbitrary property on root.
    const classes = new Map(), readers = new Map();
    const codec = (name, proto, save, create, fill, view = false) => {
        classes.set(proto, { name, save, view });
        readers.set(name, { create, fill, view });
    };
    const empty = () => null;
    codec('Object', Object.prototype, empty, () => ({}));
    codec('Dictionary', null, empty, () => Object.create(null));
    codec('Array', Array.prototype, a => {
        require(isArray(a) && a.length <= maxBytes, 'invalid or oversized array');
        return null;
    }, () => []);
    const time = call(Date.prototype.getTime);
    codec('Date', Date.prototype, d => time(d), n => new Date(n ?? NaN));

    const source = getter(RegExp.prototype, 'source');
    const flags = ['hasIndices', 'global', 'ignoreCase', 'multiline', 'dotAll',
        'unicode', 'unicodeSets', 'sticky'].map(k => getter(RegExp.prototype, k));
    codec('RegExp', RegExp.prototype, (re, encode) => {
        let f = '';
        for (let i = 0; i < flags.length; i++) if (flags[i](re)) f += 'dgimsuvy'[i];
        return list(encode(source(re)), f);
    }, p => new RegExp(p[0], p[1]));

    codec('Map', Map.prototype, (map, encode) => {
        const entries = list();
        eachMap(map, (v, k) => { entries[entries.length] = list(encode(k), encode(v)); });
        return entries;
    }, () => new Map(), (map, entries, decode) => {
        for (const [k, v] of entries) map.set(decode(k), decode(v));
    });
    codec('Set', Set.prototype, (s, encode) => {
        const entries = list();
        eachSet(s, v => { entries[entries.length] = encode(v); });
        return entries;
    }, () => new Set(), (s, entries, decode) => {
        for (const v of entries) s.add(decode(v));
    });

    const resizable = getter(ArrayBuffer.prototype, 'resizable');
    const size = getter(ArrayBuffer.prototype, 'byteLength');
    const base64 = call(Bytes.prototype.toBase64);
    codec('ArrayBuffer', ArrayBuffer.prototype, b => {
        require(!resizable(b) && size(b) <= maxBytes, 'resizable or oversized buffer');
        return base64(new Bytes(b));
    }, s => Bytes.fromBase64(s).buffer);
    for (const Type of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array,
        Uint16Array, Int32Array, Uint32Array, Float16Array, Float32Array,
        Float64Array, BigInt64Array, BigUint64Array, DataView]) {
        const dataView = Type === DataView;
        const proto = dataView ? Type.prototype : prototype(Type.prototype);
        const buffer = getter(proto, 'buffer'), offset = getter(proto, 'byteOffset');
        const length = getter(proto, dataView ? 'byteLength' : 'length');
        codec(Type.name, Type.prototype, (v, encode) => {
            const n = length(v);
            require(n <= maxBytes, 'oversized view');
            require(ownKeys(v).length === (dataView ? 0 : n), 'custom view properties');
            return list(encode(buffer(v)), offset(v), n);
        }, (p, decode) => {
            const b = decode(p[0]);
            require(b instanceof ArrayBuffer);
            return new Type(b, p[1], p[2]);
        }, null, true);
    }

    if (restoreText) {
        const nodes = JSON.parse(restoreText);
        require(isArray(nodes) && nodes.length > 0 && nodes.length <= maxNodes);
        const values = [root];
        function decode(v) {
            if (v === null || typeof v !== 'object') return v;
            require(isArray(v));
            switch (v[0]) {
                case 'undefined': return undefined;
                case 'number': return Number(v[1]);
                case 'bigint': return BigInt(v[1]);
                case 'ref':
                    require(Number.isInteger(v[1]) && hasOwn(values, v[1]));
                    return values[v[1]];
                default: throw new Invalid('QuickJS heap: invalid value');
            }
        }
        // Allocate every container before linking properties. Views depend on
        // buffers, which may occur later than the first reference to a view.
        require(nodes[0][0] === 'Global');
        for (const view of [false, true]) {
            for (let i = 1; i < nodes.length; i++) {
                const [name, payload] = nodes[i];
                const reader = readers.get(name);
                require(reader);
                if (reader.view === view) values[i] = reader.create(payload, decode);
            }
        }
        for (let i = 0; i < nodes.length; i++) {
            const [name, payload, props, extensible] = nodes[i];
            const object = values[i];
            readers.get(name)?.fill?.(object, payload, decode);
            for (const [key, bits, value] of props) {
                require(typeof key === 'string' && (i !== 0 || !reserved(key)));
                // Define data directly, even for keys such as "__proto__".
                Object.defineProperty(object, key, {
                    value: decode(value), writable: !!(bits & 1),
                    enumerable: !!(bits & 2), configurable: !!(bits & 4)
                });
            }
            if (i !== 0 && extensible === false) Object.preventExtensions(object);
        }
    }

    return function snapshot() {
        const nodes = list(), queue = list(root), ids = new Table();
        set(ids, root, 0);
        // Bound work before stringify. Rust also checks the exact UTF-8 size.
        let remaining = maxBytes;
        function charge(n) {
            remaining -= n;
            require(remaining >= 0, 'snapshot too large');
        }
        function encode(v) {
            charge(4);
            if (v === null || typeof v === 'boolean') return v;
            switch (typeof v) {
                case 'string': charge(v.length); return v;
                case 'undefined': return list('undefined');
                case 'number':
                    if (is(v, -0)) return list('number', '-0');
                    return isFinite(v) ? v : list('number', text(v));
                case 'bigint': {
                    const digits = text(v);
                    charge(digits.length);
                    return list('bigint', digits);
                }
                case 'object': {
                    let id = get(ids, v);
                    if (id === undefined) {
                        id = queue.length;
                        require(id < maxNodes, 'too many objects');
                        set(ids, v, id);
                        queue[id] = v;
                    }
                    return list('ref', id);
                }
                default: throw new Invalid('QuickJS heap: unsupported ' + typeof v);
            }
        }
        for (let i = 0; i < queue.length; i++) {
            const obj = queue[i];
            const type = i === 0 ? { name: 'Global', save: empty, view: false }
                : get(classes, prototype(obj));
            require(type, 'unsupported object prototype');
            const payload = type.save(obj, encode);
            if (typeof payload === 'string') charge(payload.length);
            const props = list();
            const keys = type.view ? list() : ownKeys(obj);
            for (let j = 0; j < keys.length; j++) {
                const key = keys[j];
                if (i === 0 && reserved(key)) continue;
                require(typeof key === 'string', 'symbol key');
                charge(key.length + 8);
                const d = descriptor(obj, key);
                require(d && hasOwn(d, 'value'), 'accessor property');
                const bits = d.writable | (d.enumerable << 1) | (d.configurable << 2);
                props[props.length] = list(key, bits, encode(d.value));
            }
            nodes[i] = list(type.name, payload, props, i === 0 || isExtensible(obj));
        }
        return stringify(nodes);
    };
})
