((emit, notify, yieldExecution) => {
    const stringify = JSON.stringify;
    const asString = String;
    const display = value => typeof value === 'string'
        ? value
        : stringify(value) ?? asString(value);
    globalThis.execution = Object.freeze({
        [Symbol.for('mcp-js.execution')]: true,
        emit: value => emit(display(value)),
        notify: value => notify(display(value)),
        yield: yieldExecution,
    });
})
