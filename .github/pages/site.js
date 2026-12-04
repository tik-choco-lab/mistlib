  (function () {
    var root = document.documentElement;
    document.getElementById('theme-toggle').addEventListener('click', function () {
      var dark = root.getAttribute('data-theme') === 'dark';
      if (dark) { root.removeAttribute('data-theme'); } else { root.setAttribute('data-theme', 'dark'); }
      try { localStorage.setItem('mistlib:theme', dark ? 'light' : 'dark'); } catch (e) {}
    });

    // Each copy button names the element to copy (data-copy-target) and, optionally,
    // a live region (data-copy-status) that announces the result to screen readers.
    // textContent yields the plain code, so entities such as &gt; are copied as ">".
    Array.prototype.forEach.call(document.querySelectorAll('[data-copy-target]'), function (btn) {
      var copyLabel = btn.textContent;
      var status = btn.dataset.copyStatus && document.getElementById(btn.dataset.copyStatus);
      var timer;
      function report(label, message) {
        btn.textContent = label;
        if (status) { status.textContent = message || ''; }
        clearTimeout(timer);
        timer = setTimeout(function () {
          btn.textContent = copyLabel;
          if (status) { status.textContent = ''; }
        }, 2400);
      }
      btn.addEventListener('click', function () {
        var text = document.getElementById(btn.dataset.copyTarget).textContent;
        var write = navigator.clipboard && navigator.clipboard.writeText
          ? navigator.clipboard.writeText(text)
          : Promise.reject(new Error('Clipboard unavailable'));
        write.then(function () {
          report(btn.dataset.copiedLabel, btn.dataset.copiedMessage);
        }, function () {
          if (btn.dataset.failedMessage) { report(copyLabel, btn.dataset.failedMessage); }
        });
      });
    });
  })();
