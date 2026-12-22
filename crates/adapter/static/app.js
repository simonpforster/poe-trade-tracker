// The watch list lives in localStorage only (no accounts). Every page that loads this
// script is complete without it.
(function () {
  'use strict';
  var KEY = 'ptt.watch', MAX = 24, ID = /^[0-9a-f]{32}$/;

  function load() {
    try {
      var v = JSON.parse(localStorage.getItem(KEY) || '[]');
      return (Array.isArray(v) ? v : []).filter(function (e) {
        return e && ID.test(e.id);
      }).slice(0, MAX);
    } catch (_) { return []; }
  }
  function save(list) {
    try { localStorage.setItem(KEY, JSON.stringify(list)); } catch (_) {}
  }
  function find(list, id) {
    for (var i = 0; i < list.length; i++) if (list[i].id === id) return i;
    return -1;
  }

  function watchButton() {
    var btn = document.getElementById('watch-btn');
    if (!btn) return;
    var id = btn.dataset.id;
    var paint = function () {
      btn.textContent = find(load(), id) < 0 ? 'Watch' : 'Unwatch';
    };
    // Coming from the track form (which set the flag): watch it once.
    var fresh = false;
    try { fresh = sessionStorage.getItem('ptt.new') === '1'; sessionStorage.removeItem('ptt.new'); } catch (_) {}
    if (fresh) {
      var list = load();
      if (find(list, id) < 0 && list.length < MAX) { list.push({ id: id, label: '' }); save(list); }
    }
    btn.hidden = false;
    paint();
    btn.addEventListener('click', function () {
      var list = load(), i = find(list, id);
      if (i < 0) {
        if (list.length >= MAX) { alert('You can watch up to ' + MAX + ' searches.'); return; }
        list.push({ id: id, label: '' });
      } else list.splice(i, 1);
      save(list);
      paint();
    });
  }

  function watchList() {
    var box = document.getElementById('watch');
    if (!box) return;
    var tiles = document.getElementById('tiles');
    var intro = document.getElementById('intro');
    var compare = box.querySelector('[data-act=compare]');

    function name(tile, label) {
      tile.querySelector('.t-name').textContent = label || tile.dataset.label;
    }
    function order() {
      return Array.prototype.map.call(tiles.querySelectorAll('.tile'), function (t) { return t.dataset.id; });
    }
    function persist() {
      var old = load(), next = order().map(function (id) {
        var i = find(old, id);
        return { id: id, label: i < 0 ? '' : old[i].label };
      });
      save(next);
      if (!next.length) show([]);
    }
    function picked() {
      return Array.prototype.filter.call(tiles.querySelectorAll('.tile'), function (t) {
        var c = t.querySelector('.t-sel');
        return c && c.checked;
      }).map(function (t) { return t.dataset.id; });
    }
    function sync() {
      var n = picked().length;
      compare.disabled = n < 2 || n > 5;
    }
    function show(list) {
      box.hidden = !list.length;
      intro.hidden = list.length > 0;
    }

    var list = load();
    show(list);
    if (!list.length) return;
    var ids = list.map(function (e) { return e.id; }).join(',');
    fetch('/fragments/tiles?ids=' + ids, { headers: { Accept: 'text/html' } })
      .then(function (r) { if (!r.ok) throw 0; return r.text(); })
      .then(function (html) {
        tiles.innerHTML = html;
        Array.prototype.forEach.call(tiles.querySelectorAll('.tile'), function (t) {
          var i = find(list, t.dataset.id);
          if (i >= 0 && list[i].label) name(t, list[i].label);
        });
        sync();
      })
      .catch(function () { tiles.textContent = 'Could not load your searches. Try again later.'; });

    box.addEventListener('change', sync);
    box.addEventListener('click', function (e) {
      var b = e.target.closest('[data-act]');
      if (!b) return;
      var act = b.dataset.act, tile = b.closest('.tile');
      if (act === 'compare') {
        location.href = '/compare?ids=' + picked().join(',');
      } else if (act === 'remove') {
        tile.remove(); persist(); sync();
      } else if (act === 'up' && tile.previousElementSibling) {
        tile.parentNode.insertBefore(tile, tile.previousElementSibling); persist();
      } else if (act === 'down' && tile.nextElementSibling) {
        tile.parentNode.insertBefore(tile.nextElementSibling, tile); persist();
      } else if (act === 'rename') {
        var cur = tile.querySelector('.t-name').textContent;
        var label = prompt('Label for this search (empty to reset)', cur);
        if (label === null) return;
        label = label.trim().slice(0, 80);
        name(tile, label);
        var all = load(), i = find(all, tile.dataset.id);
        if (i >= 0) { all[i].label = label; save(all); }
      }
    });
  }

  document.addEventListener('submit', function (e) {
    if (e.target.matches('form[action="/track"]')) {
      try { sessionStorage.setItem('ptt.new', '1'); } catch (_) {}
    }
  });

  watchButton();
  watchList();
})();
