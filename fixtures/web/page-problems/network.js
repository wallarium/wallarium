'use strict';
async function weather() {
  const answer = await fetch('https://weather.example.org/now?key=SECRET&city=Home');
  return answer.json();
}
async function show() { await weather(); }
show();
