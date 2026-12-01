'use strict';
// First-party authored oracle: errors paint magenta; no native pixel heuristic.
let calls = 0;
const reloaded = location.pathname.endsWith('/reloaded.html');
function insist(value) { if (!value) { document.documentElement.style.background = '#ff00ff'; throw Error('property fixture contract'); } }
window.wallpaperPropertyListener = {
  applyUserProperties(properties) {
    calls++;
    const keys = Object.keys(properties).sort();
    if (calls === 1) {
      insist(keys.join(',') === '__proto__,choice,missing,navigate,nullable,numeric_bool,phase');
      insist(Object.getPrototypeOf(properties) === Object.prototype);
      insist(Object.hasOwn(properties, '__proto__'));
      const literal = properties.__proto__.value;
      insist(Object.getPrototypeOf(literal) === Object.prototype);
      insist(literal.__proto__ === 'literal' && literal.constructor === 'literal');
      insist(Array.isArray(literal.array) && literal.array.length === 3);
      insist(literal.array[0] === 1 && literal.array[1] === false && literal.array[2] === null);
      insist(Object.getOwnPropertyDescriptor(literal.array, '0').configurable === false);
      const descriptor = Object.getOwnPropertyDescriptor(properties, '__proto__');
      insist(descriptor.enumerable && descriptor.writable && !descriptor.configurable);
      insist(!Object.hasOwn(properties.missing, 'value') && properties.nullable.value === null);
      insist(properties.choice.value === 1 && properties.choice.text === 'Numeric');
      insist(!Object.hasOwn(properties.choice, 'options') && !Object.hasOwn(properties.choice, 'type'));
      insist(typeof properties.navigate.value === 'boolean');
      insist(typeof properties.numeric_bool.value === 'boolean' && properties.numeric_bool.value === true);
      if (reloaded) {
        insist(properties.phase.value === 2 && properties.navigate.value === true);
        document.documentElement.style.background = '#134f9d';
      } else {
        insist(properties.phase.value === 1 && properties.navigate.value === false);
        document.documentElement.style.background = '#ff0000';
      }
    } else if (calls === 2) {
      insist(!reloaded && keys.join(',') === 'phase' && properties.phase.value === 2);
      document.documentElement.style.background = '#00ff00';
    } else {
      insist(!reloaded && calls === 3 && keys.join(',') === 'navigate' && properties.navigate.value === true);
      // Authored navigation, not an engine readiness delay or test-only provider hook.
      setTimeout(() => { location.href = './reloaded.html'; }, 0);
    }
  }
};
