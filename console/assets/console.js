// A program is told the kind of refusal before its sentence ("conflict: …"); a person reads the
// sentence. This runs after the shell has put the server's words beside the form, and in #status
// for a screen reader, and before either is drawn or read out.
document.addEventListener("htmx:responseError", function () {
  document.querySelectorAll("p.ui-note, #status p").forEach(function (note) {
    note.textContent = note.textContent.replace(/(^|: )(conflict|not found|invalid argument `[^`]*`): /, "$1");
  });
});

// The current page's link says so: aria-current="page", which a screen reader reads and the
// stylesheet draws. Without script the heading still names the page.
(function () {
  function mark() {
    var here = location.pathname === "/" ? "/domain" : location.pathname;
    document.querySelectorAll("nav a").forEach(function (a) {
      if (a.origin === location.origin && a.pathname === here) a.setAttribute("aria-current", "page");
      else a.removeAttribute("aria-current");
    });
  }
  document.addEventListener("DOMContentLoaded", mark);
})();
