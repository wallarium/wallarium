// Every preceding blocking script must resolve to its distinct authored file.
const expected = Array.from({ length: 14 }, (_, i) => i + 1);
if (JSON.stringify(window.loadedPaths) === JSON.stringify(expected)) {
  document.documentElement.style.background = 'rgb(19,79,157)';
} else {
  document.documentElement.style.background = 'rgb(203,37,59)';
}
