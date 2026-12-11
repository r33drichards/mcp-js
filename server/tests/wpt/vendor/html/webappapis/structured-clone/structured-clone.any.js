runStructuredCloneBatteryOfTests({
  structuredClone: (obj, transfer) => {
    return new Promise(resolve => {
      resolve(self.structuredClone(obj, { transfer }));
    });
  },
  hasDocument: typeof document !== "undefined",
});
