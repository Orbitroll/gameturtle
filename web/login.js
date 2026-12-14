'use strict';
const form = document.getElementById('form');
const statusEl = document.getElementById('status');
const go = document.getElementById('go');

form.addEventListener('submit', async e => {
  e.preventDefault();
  go.disabled = true;
  statusEl.className = 'status';
  statusEl.textContent = 'Checking…';
  let message = 'Could not reach the PC.';
  try {
    const r = await fetch('/api/login', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password: document.getElementById('password').value }),
    });
    if (r.status === 204) { location.reload(); return; }
    if (r.status === 429) {
      const mins = Math.ceil((+r.headers.get('Retry-After') || 60) / 60);
      message = `Too many wrong attempts. Try again in ${mins} min.`;
    } else if (r.status === 401) {
      message = 'Wrong password.';
    }
  } catch { /* network error: keep the default message */ }
  statusEl.className = 'status err';
  statusEl.textContent = message;
  go.disabled = false;
});
