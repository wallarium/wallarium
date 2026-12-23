"use strict";
// Green requires both Blob onload stages, code from strings that runs AND actual CSP
// refusal of each URL.
// Startup red and failure magenta cannot satisfy the full-frame native oracle.
let failed = false;
const watchdog = setTimeout(fail, 6000);
function fail() {
  failed = true;
  document.documentElement.style.background = "rgb(255,0,255)";
  if (document.body) document.body.style.background = "rgb(255,0,255)";
}
function blobScript(code) {
  return new Promise((resolve, reject) => {
    const url = URL.createObjectURL(new Blob([code], {type: "text/javascript"}));
    const script = document.createElement("script");
    script.onload = () => { URL.revokeObjectURL(url); resolve(); };
    script.onerror = () => { URL.revokeObjectURL(url); reject(new Error("Blob script refused")); };
    script.src = url;
    document.head.appendChild(script);
  });
}
function blockedScript(url, prefix) {
  return new Promise((resolve, reject) => {
    const onViolation = event => {
      if (event.effectiveDirective === "script-src-elem" && event.blockedURI.startsWith(prefix)) {
        document.removeEventListener("securitypolicyviolation", onViolation);
        resolve();
      }
    };
    document.addEventListener("securitypolicyviolation", onViolation);
    const script = document.createElement("script");
    script.onload = () => reject(new Error("forbidden script loaded"));
    // onerror alone could be a network failure; only the CSP event qualifies.
    script.onerror = () => {};
    script.src = url;
    document.head.appendChild(script);
  });
}
window.policyControls = async () => {
  // Wallpaper pages build code from strings: a clock that reschedules itself with
  // setTimeout("tick()", 1000) stands still when the policy refuses it.
  eval("window.evalRan = true");
  new Function("window.functionRan = true")();
  const stringTimers = new Promise(resolve => {
    let ticks = 0;
    window.tick = () => {
      if (++ticks === 3) resolve();
      else setTimeout("tick()", 10);
    };
    setTimeout("tick()", 10);
  });
  await Promise.all([
    stringTimers,
    blockedScript("data:text/javascript,window.forbiddenRan=true", "data"),
    blockedScript("https://example.invalid/forbidden.js", "https://example.invalid")
  ]);
  if (!window.evalRan || !window.functionRan || window.forbiddenRan || window.blobStages !== 2 || failed) throw new Error("policy oracle failed");
  clearTimeout(watchdog);
  document.documentElement.style.background = "rgb(19,157,67)";
  if (document.body) document.body.style.background = "rgb(19,157,67)";
};
window.addEventListener("load", async () => {
  try {
    await blobScript("window.blobStages = 1;");
    await blobScript("window.blobStages += 1;");
    await window.policyControls();
  } catch (error) { console.error(error); fail(); }
});
