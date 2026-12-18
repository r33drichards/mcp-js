// Adapt the server's timer ops to a single-threaded WASI command.
// The queue and host callbacks stay private to the bootstrap closure.
(function (write, now, install) {
    const pending = new Map();
    function sleep(ms) {
        let wake;
        const promise = new Promise(resolve => { wake = resolve; });
        pending.set(promise, { at: now() + ms, wake, ref: true });
        return promise;
    }
    install({ core: {
        ops: { op_console_write: write, op_timer_sleep: sleep },
        unrefOpPromise(promise) {
            const timer = pending.get(promise);
            if (timer) timer.ref = false;
        },
        refOpPromise(promise) {
            const timer = pending.get(promise);
            if (timer) timer.ref = true;
        },
    } });

    // Fire one timer per turn so the host drains microtasks between callbacks.
    return function advance() {
        let next, referenced = false;
        for (const [promise, timer] of pending) {
            if (timer.ref) referenced = true;
            if (!next || timer.at < next.at) next = { promise, ...timer };
        }
        if (!referenced) return -1;
        const delay = next.at - now();
        if (delay > 0) return delay;
        pending.delete(next.promise);
        next.wake();
        return 0;
    };
})
