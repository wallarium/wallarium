// Fixed trusted factory. It tells what kind of trouble the page has, by the events
// themselves; the words are in the console.
(function(report) {
  'use strict';
  const EXCEPTION = 1, REFUSAL = 2, REJECTED_TYPE_ERROR = 3, MEDIA = 4;
  const later = setTimeout, top = window;
  const DomError = DOMException, LanguageError = Error, WrongType = TypeError;
  const Media = HTMLMediaElement, Source = HTMLSourceElement;

  addEventListener('securitypolicyviolation', function(event) {
    if (!event.isTrusted || event.disposition !== 'enforce') return;
    report(REFUSAL, event.effectiveDirective, event.blockedURI);
  }, true);

  // After the page's own listeners had their say.
  function afterPage(event, check) {
    if (event.isTrusted) later(function() { if (!event.defaultPrevented) check(); }, 0);
  }

  addEventListener('error', function(event) {
    const target = event.target;
    if (target === top) {
      // Without an exception and a place in a script it is only a notice of the browser,
      // as of a ResizeObserver that has more to do.
      if (event.error == null && !event.lineno) return;
      afterPage(event, function() { report(EXCEPTION, event.message, event.filename); });
    } else if (target instanceof Media) {
      afterPage(event, function() {
        // The page may have gone on to another file; an empty address is no file.
        const code = target.error && target.error.code;
        if ((code === 3 || code === 4) && target.getAttribute('src') !== '') {
          // A refused address is never the current one.
          report(MEDIA, '', target.currentSrc || target.src);
        }
      });
    } else if (target instanceof Source && target.parentNode instanceof Media) {
      const media = target.parentNode;
      afterPage(event, function() {
        // Any other <source> that plays makes this one no trouble; without an address
        // it is no file.
        if (media.networkState === 3 && target.getAttribute('src')) report(MEDIA, '', target.src);
      });
    }
  }, true);

  addEventListener('unhandledrejection', function(event) {
    const reason = event.reason;
    // Errors of the DOM, as an interrupted play(), and other values are the ordinary
    // course of a page. An error of the language is a broken script.
    if (!(reason instanceof LanguageError) || reason instanceof DomError) return;
    // A refused fetch() or import() rejects with a TypeError too.
    const code = reason instanceof WrongType ? REJECTED_TYPE_ERROR : EXCEPTION;
    afterPage(event, function() { report(code, String(reason.message), ''); });
  });
  return true;
})
