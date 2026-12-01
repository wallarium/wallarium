import * as WEColor from 'WEColor';
export function update(value) {
  return WEColor.hsv2rgb({x: Date.now() / 10000, y: 1, z: 1});
}
