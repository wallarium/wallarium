let count = 0;
export function update(value) {
  count += 1;
  if (Date.now() !== Date.now()) throw new Error('unstable clock');
  return {x: count, y: value.y, z: value.z};
}
