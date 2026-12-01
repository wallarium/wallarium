// Fixed trusted factory. Catalogue values enter as typed V8 arguments, never code.
(function(namespace, count) {
  'use strict';
  if (typeof namespace !== 'string' || !/^[0-9a-f]{32}$/.test(namespace) ||
      !Number.isInteger(count) || count < 1 || count > 32) {
    throw new TypeError('invalid imported-image catalogue');
  }
  const getDescriptor = Object.getOwnPropertyDescriptor;
  const define = Object.defineProperty;
  const apply = Reflect.apply;
  const prototype = HTMLImageElement.prototype;
  const original = getDescriptor(prototype, 'src');
  if (!original || typeof original.get !== 'function' ||
      typeof original.set !== 'function' || !original.configurable) {
    throw new TypeError('imported-image src descriptor unavailable');
  }
  // No authored code gets a reference to this null-prototype literal whitelist.
  const aliases = Object.create(null);
  for (let slot = 0; slot < count; slot++) {
    const route = '/__wlr_imports_v1/' + namespace + '/' + slot + '.png';
    aliases['file://' + route] = route;
    aliases['file:///' + route] = route;
  }
  const nativeSetter = original.set;
  // Setter syntax preserves normal this/arity/name/non-constructability. For all
  // unmatched values native WebIDL owns receiver checks, coercion and exceptions.
  const holder = {
    set src(value) {
      const mapped = typeof value === 'string' && value.length <= 128
        ? aliases[value] : undefined;
      return apply(nativeSetter, this, [mapped === undefined ? value : mapped]);
    }
  };
  const setter = getDescriptor(holder, 'src').set;
  define(prototype, 'src', {
    get: original.get,
    set: setter,
    enumerable: original.enumerable,
    configurable: original.configurable
  });
  const installed = getDescriptor(prototype, 'src');
  if (installed.get !== original.get || installed.set !== setter ||
      installed.enumerable !== original.enumerable ||
      installed.configurable !== original.configurable) {
    throw new TypeError('imported-image src installation failed');
  }
  const attribute = getDescriptor(Element.prototype, 'setAttribute');
  if (!attribute || typeof attribute.value !== 'function') {
    throw new TypeError('imported-image setAttribute unavailable');
  }
  const nativeAttribute = attribute.value;
  const complete = getDescriptor(prototype, 'complete');
  if (!complete || typeof complete.get !== 'function') {
    throw new TypeError('imported-image brand getter unavailable');
  }
  const nativeComplete = complete.get;
  const methods = {
    setAttribute(name, value) {
      if (arguments.length >= 2 && name === 'src' &&
          typeof value === 'string' && value.length <= 128) {
        const mapped = aliases[value];
        if (mapped !== undefined) {
          // Captured native getter certifies image brand without authored hooks.
          // Other Elements retain their literal attribute and native errors.
          try { apply(nativeComplete, this, []); }
          catch (_) { return apply(nativeAttribute, this, arguments); }
          arguments[1] = mapped;
          return apply(nativeAttribute, this, arguments);
        }
      }
      return apply(nativeAttribute, this, arguments);
    }
  };
  // Imports-only own method; Element.prototype and unmatched WebIDL stay native.
  define(prototype, 'setAttribute', {
    value: methods.setAttribute,
    writable: attribute.writable,
    enumerable: attribute.enumerable,
    configurable: attribute.configurable
  });
  return true;
})
