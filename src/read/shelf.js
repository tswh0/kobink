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
