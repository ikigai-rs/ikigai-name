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
