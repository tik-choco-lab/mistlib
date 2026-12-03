  (function () {
    var root = document.documentElement;
    document.getElementById('theme-toggle').addEventListener('click', function () {
      var dark = root.getAttribute('data-theme') === 'dark';
      if (dark) { root.removeAttribute('data-theme'); } else { root.setAttribute('data-theme', 'dark'); }
      try { localStorage.setItem('mistlib:theme', dark ? 'light' : 'dark'); } catch (e) {}
    });

    var btn = document.getElementById('copy-btn');
    var copyLabel = btn.textContent;
    btn.addEventListener('click', function () {
      var text = document.getElementById('install-cmd').textContent;
      navigator.clipboard.writeText(text).then(function () {
        btn.textContent = btn.dataset.copiedLabel;
        setTimeout(function () { btn.textContent = copyLabel; }, 1600);
      }).catch(function () {});
    });
  })();
