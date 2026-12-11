add_completion_callback(function (tests, harnessStatus) {
  var result = {
    status: harnessStatus.status,
    message: harnessStatus.message || null,
    tests: tests.map(function (t) {
      return {
        name: t.name,
        status: t.status,
        message: t.message || null,
      };
    }),
  };
  console.log("__WPT_RESULT__" + JSON.stringify(result));
});
