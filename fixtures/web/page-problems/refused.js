'use strict';
// The network, in the ways that leave no place of the call in the error.
const forecast = 'https://api.example.org/forecast/SECRET/37.8,-122.4';
import(forecast + '.js');
const script = document.createElement('script');
script.src = URL.createObjectURL(new Blob([`(async () => fetch('${forecast}'))();`]));
document.documentElement.append(script);
new WebSocket('wss://bob:SECRET@live.example.org:8443/SECRET');
setTimeout(() => console.error(`no answer from ${forecast}`), 300);
// A broken script is one with the network closed too.
setTimeout(() => { null.weather; }, 500);
