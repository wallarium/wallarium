# First-party startup-only capture oracles

`static.html` has four independent literal corner colors and a static opaque
background. `black.html` is legitimately all black and has no animation.
`delayed.html` runs one deliberately blocking200ms resource before completing
load; its red placeholder must never pass the final blue first-frame oracle.
That fixture delay is not an engine sleep or readiness threshold.

These fixtures do not prove that arbitrary post-load JavaScript is finished.
The TWO-capture prototype still cannot observe failed PresentationFeedback from
the pinned Chromium135 ForceRedraw implementation. Native tests are required;
CPU state tests are not compositor evidence.

`nav-a.html` replaces its main document with literal B when listener band0 is
set. B's distinct new listener changes its literal on band1; an old A listener
would instead navigate to a missing page. `nav-rapid-a.html` traverses a real
intermediate document before B. These are actual same-origin CEF navigations,
not test-assigned document IDs. `nav-missing.html` and `nav-external.html` test
HTTP404 and forbidden main navigation respectively, without admitting external
assets or changing the CSP.

The host can hold an immutable A canvas through navigation and then return it;
the receiver owns only one canvas and does not promise a second simultaneous
frame. Debug-only host/helper faults separately withhold one capture, replay an
old tagged result or report success=false. They do not fabricate old untagged
OnPaint pixels: that input cannot establish document identity or a finite
engine rejection contract.

At CSS2304x1440/DPR1.25, static.html's8CSSpx corners are10x10 physical pixels.
The fullsize native oracle compares every2880x1800 BGRA pixel with these literal
rectangles and background; exact GPU transfer is checked independently.
