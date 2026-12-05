let offline = {};

try {
  offline = JSON.parse(localStorage.getItem('kobink:offline')) || {};
} catch {}

document.querySelectorAll('.book').forEach((book) => {
  const id = book.dataset.book || (book.querySelector('a')?.getAttribute('href') || '').split('/').pop();

  if (!offline[id]) return;

  const mark = document.createElement('span');
  mark.className = 'offline-mark';
  mark.textContent = 'Offline';
  book.querySelector('.cover')?.append(mark);
});

document.querySelectorAll('.book img').forEach((image) => {
  const drop = () => image.remove();

  if (image.complete && image.naturalWidth === 0) {
    drop();
    return;
  }

  image.addEventListener('error', drop, { once: true });
});

let armed = null;
let disarmTimer = null;

function disarm() {
  clearTimeout(disarmTimer);
  disarmTimer = null;
  if (!armed) return;
  delete armed.dataset.confirm;
  if (armed.dataset.label) {
    armed.setAttribute('aria-label', armed.dataset.label);
    armed.title = armed.dataset.label;
  }
  armed = null;
}

document.addEventListener('click', (event) => {
  if (armed && !event.target.closest('.cover-action')) disarm();
});

document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape') disarm();
});

document.querySelector('.shelf-grid')?.addEventListener('click', (event) => {
  const button = event.target.closest('.cover-action');
  if (!button || button.disabled) return;

  event.preventDefault();
  event.stopPropagation();

  const book = button.closest('.book');
  const id = book?.dataset.book;
  if (!id) return;

  const action = button.dataset.action;
  if (action === 'unread' && button.dataset.confirm !== 'true') {
    disarm();
    button.dataset.label = button.dataset.label || button.getAttribute('aria-label') || 'Mark as unread';
    button.dataset.confirm = 'true';
    button.setAttribute('aria-label', 'Tap again to mark unread');
    button.title = 'Tap again to mark unread';
    armed = button;
    disarmTimer = setTimeout(disarm, 3000);
    return;
  }

  disarm();
  const body =
    action === 'read'
      ? { percent: 100, chapter: '', chapter_percent: 100, page: 0, status: 'Finished' }
      : { percent: 0, chapter: '', chapter_percent: 0, page: 0, status: 'ReadyToRead' };

  const controls = book.querySelectorAll('.cover-action');
  controls.forEach((control) => {
    control.disabled = true;
  });

  fetch(`/read/${id}/progress`, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
    .then((response) => {
      if (!response.ok) throw new Error(String(response.status));

      try {
        const pending = JSON.parse(localStorage.getItem('kobink:progress')) || {};
        if (pending[id]) {
          delete pending[id];
          localStorage.setItem('kobink:progress', JSON.stringify(pending));
        }
      } catch {}

      window.location.reload();
    })
    .catch(() => {
      controls.forEach((control) => {
        control.disabled = false;
      });
    });
});

const searchWrap = document.querySelector('.shelf-search');
const searchInput = document.getElementById('shelf-search');
const searchCount = document.getElementById('shelf-search-count');
const searchClear = document.getElementById('shelf-search-clear');
const searchEmpty = document.getElementById('shelf-empty');

if (searchInput) {
  const fold = (value) =>
    (value || '')
      .normalize('NFD')
      .replace(/[\u0300-\u036f]/g, '')
      .toLowerCase();

  const items = Array.from(document.querySelectorAll('.book'), (el) => ({
    el,
    text: fold(
      `${el.querySelector('.name')?.textContent || ''} ${el.querySelector('.by')?.textContent || ''} ${el.dataset.series || ''}`
    ),
    visible: true,
  }));

  if (items.length === 0) {
    if (searchWrap) searchWrap.hidden = true;
  } else {
    const applySearch = () => {
      const raw = searchInput.value;
      const query = fold(raw).trim();
      const terms = query ? query.split(/\s+/) : [];
      let shown = 0;

      for (let i = 0; i < items.length; i += 1) {
        const item = items[i];
        let match = true;
        for (let j = 0; j < terms.length; j += 1) {
          if (!item.text.includes(terms[j])) {
            match = false;
            break;
          }
        }
        if (match) shown += 1;
        if (item.visible !== match) {
          item.visible = match;
          item.el.hidden = !match;
        }
      }

      if (armed && armed.closest('.book')?.hidden) disarm();
      if (searchClear) searchClear.hidden = raw.length === 0;
      if (searchCount) searchCount.textContent = query ? `${shown}/${items.length}` : '';
      if (searchEmpty) searchEmpty.hidden = !query || shown > 0;
    };

    searchInput.addEventListener('input', applySearch);
    searchInput.addEventListener('search', applySearch);
    searchInput.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') {
        if (searchInput.value) {
          searchInput.value = '';
          applySearch();
        } else {
          searchInput.blur();
        }
      } else if (event.key === 'Enter') {
        searchInput.blur();
      }
    });

    searchClear?.addEventListener('click', () => {
      searchInput.value = '';
      applySearch();
      searchInput.focus();
    });

    document.addEventListener('keydown', (event) => {
      if (
        event.key !== '/' ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        event.target === searchInput ||
        event.target?.isContentEditable ||
        /^(INPUT|TEXTAREA|SELECT)$/.test(event.target?.tagName || '')
      ) {
        return;
      }
      event.preventDefault();
      searchInput.focus();
      searchInput.select();
    });

    if (searchInput.value) applySearch();
  }
}
