// Searches the index Zola writes at build time, loaded on first use from this site
(function () {
  var input = document.getElementById('q');
  var hits = document.getElementById('hits');
  var pages = document.getElementById('pages');

  if (!input || !hits || !pages) {
    return;
  }

  var index = null;
  var loading = null;

  function load() {
    if (!loading) {
      loading = fetch(input.dataset.index)
        .then(function (res) {
          return res.json();
        })
        .then(function (docs) {
          index = docs.filter(function (doc) {
            return doc.body;
          }).map(function (doc) {
            return {
              url: doc.url,
              title: doc.title || '',
              body: doc.body || '',
              hay: ((doc.title || '') + ' ' + (doc.description || '') + ' ' + (doc.body || '')).toLowerCase()
            };
          });
        });
    }

    return loading;
  }

  function snippet(body, word) {
    var at = body.toLowerCase().indexOf(word);

    if (at < 0) {
      return body.slice(0, 110);
    }

    var start = Math.max(0, at - 40);
    var space = body.indexOf(' ', start);

    if (start > 0 && space >= 0 && space < at) {
      start = space + 1;
    }


    return (start > 0 ? '…' : '') + body.slice(start, start + 110).trim() + '…';
  }

  // Every word must appear, a word in the title counts more than one in the text
  function score(doc, words) {
    var title = doc.title.toLowerCase();
    var total = 0;

    for (var i = 0; i < words.length; i++) {
      if (doc.hay.indexOf(words[i]) < 0) {
        return 0;
      }

      total += title.indexOf(words[i]) >= 0 ? 10 : 1;
      total += doc.hay.split(words[i]).length - 1 > 3 ? 1 : 0;
    }

    return total;
  }

  function render(query) {
    var words = query.toLowerCase().split(/\s+/).filter(Boolean);
    hits.textContent = '';

    if (!words.length) {
      hits.hidden = true;
      pages.hidden = false;
      return;
    }

    var found = index
      .map(function (doc) {
        return { doc: doc, score: score(doc, words) };
      })
      .filter(function (hit) {
        return hit.score > 0;
      })
      .sort(function (a, b) {
        return b.score - a.score;
      })
      .slice(0, 8);

    if (!found.length) {
      var none = document.createElement('li');
      none.className = 'none';
      none.textContent = 'No page matches. Try fewer words.';
      hits.appendChild(none);
    }

    found.forEach(function (hit) {
      var li = document.createElement('li');
      var a = document.createElement('a');
      var small = document.createElement('small');
      a.href = hit.doc.url;
      a.textContent = hit.doc.title;
      small.textContent = snippet(hit.doc.body, words[0]);
      a.appendChild(small);
      li.appendChild(a);
      hits.appendChild(li);
    });

    hits.hidden = false;
    pages.hidden = true;
  }

  input.addEventListener('focus', load, { once: true });
  input.addEventListener('input', function () {
    var query = input.value;
    load().then(function () {
      if (input.value === query) {
        render(query);
      }
    });
  });
  input.addEventListener('keydown', function (event) {
    if (event.key === 'Escape') {
      input.value = '';
      render('');
    }
  });
})();
