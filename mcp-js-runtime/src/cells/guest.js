((save, read, write, notify, yieldControl) => {
    const stringify = JSON.stringify;
    const asString = String;
    const display = value => typeof value === 'string'
        ? value
        : stringify(value) ?? asString(value);
    globalThis.text = value => write(display(value));
    globalThis.notify = value => notify(display(value));
    globalThis.yield_control = yieldControl;
    globalThis.store = (key, value) => {
        const encoded = stringify(value);
        if (encoded === undefined) throw new TypeError('Expected a JSON value');
        save(key, encoded);
    };
    globalThis.load = read;
})
