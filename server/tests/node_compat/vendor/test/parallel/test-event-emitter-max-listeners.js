'use strict';
const common = require('../common');
const assert = require('assert');
const events = require('events');
const e = new events.EventEmitter();

e.on('maxListeners', common.mustCall());

e.setMaxListeners(42);

const rangeErrorObjs = [NaN, -1];
const typeErrorObj = 'and even this';

for (const obj of rangeErrorObjs) {
  assert.throws(
    () => e.setMaxListeners(obj),
    {
      code: 'ERR_OUT_OF_RANGE',
      name: 'RangeError',
    }
  );

  assert.throws(
    () => events.defaultMaxListeners = obj,
    {
      code: 'ERR_OUT_OF_RANGE',
      name: 'RangeError',
    }
  );
}

assert.throws(
  () => e.setMaxListeners(typeErrorObj),
  {
    code: 'ERR_INVALID_ARG_TYPE',
    name: 'TypeError',
  }
);

assert.throws(
  () => events.defaultMaxListeners = typeErrorObj,
  {
    code: 'ERR_INVALID_ARG_TYPE',
    name: 'TypeError',
  }
);

e.emit('maxListeners');

{
  const { EventEmitter, defaultMaxListeners } = events;
  for (const obj of rangeErrorObjs) {
    assert.throws(() => EventEmitter.setMaxListeners(obj), {
      code: 'ERR_OUT_OF_RANGE',
    });
  }

  assert.throws(() => EventEmitter.setMaxListeners(typeErrorObj), {
    code: 'ERR_INVALID_ARG_TYPE',
  });

  assert.throws(
    () => EventEmitter.setMaxListeners(defaultMaxListeners, 'INVALID_EMITTER'),
    { code: 'ERR_INVALID_ARG_TYPE' }
  );
}
