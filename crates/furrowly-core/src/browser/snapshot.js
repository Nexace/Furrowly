// Runs only in Furrowly's isolated world (main frame), called as `(SCRIPT)(op, arg)`.
// The ref tables live in this world's globals: page scripts cannot see or forge them,
// and the DOM is never marked. A ref is never reused, so a stale ref fails instead of
// naming another element. Returns plain JSON; sensitivity is decided in Rust.
((op, arg) => {
  const S = globalThis.__furrowly || (globalThis.__furrowly = {
    refs: new WeakMap(), // element -> "eN"
    els: new Map(), // "eN" -> WeakRef(element)
    next: 0,
    typing: null, // the element a Type/Write is aimed at
  });
  const MAX_ELEMENTS = 300;
  const ROLES = new Set(['button', 'link', 'checkbox', 'radio', 'switch', 'tab', 'menuitem',
    'option', 'combobox', 'textbox', 'searchbox']);
  const collapse = (s) => String(s == null ? '' : s).replace(/\s+/g, ' ').trim();
  const cap = (s, n) => collapse(s).slice(0, n);
  // Head and tail, so a sensitive word cannot be hidden past a cut.
  const raw = (s) => {
    if (s == null) return null;
    s = String(s);
    return s.length > 4096 ? s.slice(0, 2048) + ' ' + s.slice(-2048) : s;
  };
  const refOf = (el) => {
    let r = S.refs.get(el);
    if (!r) {
      r = 'e' + ++S.next;
      S.refs.set(el, r);
      S.els.set(r, new WeakRef(el));
    }
    return r;
  };
  const labelText = (el) => {
    const parts = [];
    for (const id of (el.getAttribute('aria-labelledby') || '').split(/\s+/)) {
      const l = id && document.getElementById(id);
      if (l) parts.push(l.textContent);
    }
    if (el.labels) for (const l of el.labels) parts.push(l.textContent);
    return collapse(parts.join(' '));
  };
  const field = (el) => {
    const tag = el.tagName.toLowerCase();
    let type = tag === 'input' ? el.type : null;
    // A text field masked with CSS is treated like a password field.
    const sec = getComputedStyle(el).webkitTextSecurity;
    if (sec && sec !== 'none') type = 'password';
    return {
      tag,
      input_type: type,
      autocomplete: raw(el.getAttribute('autocomplete')),
      name: raw(el.getAttribute('name')),
      id: raw(el.id || null),
      aria_label: raw(el.getAttribute('aria-label')),
      placeholder: raw(el.getAttribute('placeholder')),
      label: raw(labelText(el) || null),
    };
  };
  const nameOf = (el) => {
    const tag = el.tagName;
    for (const v of [el.getAttribute('aria-label'), labelText(el), el.getAttribute('alt'),
      el.getAttribute('title'), el.getAttribute('placeholder')]) {
      if (collapse(v)) return cap(v, 80);
    }
    if (tag === 'INPUT' && ['button', 'submit', 'reset'].includes(el.type)) return cap(el.value, 80);
    if (['INPUT', 'TEXTAREA', 'SELECT', 'IFRAME', 'FRAME'].includes(tag)) return '';
    const img = el.querySelector && el.querySelector('img[alt]');
    return cap(el.innerText || el.textContent || (img && img.getAttribute('alt')), 80);
  };
  const desc = (el) => (el ? { tag: el.tagName.toLowerCase(), name: nameOf(el) } : { tag: 'nothing', name: '' });
  const editable = (el) => {
    if (!el) return false;
    if (el.tagName === 'TEXTAREA') return !el.disabled && !el.readOnly;
    if (el.tagName === 'INPUT') {
      return !el.disabled && !el.readOnly && !['button', 'submit', 'reset', 'image', 'checkbox', 'radio',
        'file', 'hidden', 'range', 'color'].includes(el.type);
    }
    return el.isContentEditable;
  };
  const isFrame = (el) => !!el && ['IFRAME', 'FRAME', 'OBJECT', 'EMBED'].includes(el.tagName);
  // Elements that may carry an author shadow root (custom elements and this list).
  const HOSTABLE = new Set(['ARTICLE', 'ASIDE', 'BLOCKQUOTE', 'BODY', 'DIV', 'FOOTER', 'H1', 'H2', 'H3',
    'H4', 'H5', 'H6', 'HEADER', 'MAIN', 'NAV', 'P', 'SECTION', 'SPAN']);
  // The focused element, followed into open shadow trees. A closed shadow tree still
  // reports only its host.
  const deep = () => {
    let a = document.activeElement;
    while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
    return a;
  };
  const kind = (el) => {
    const tag = el.tagName;
    if (isFrame(el)) return 'iframe';
    if (tag === 'A' && el.hasAttribute('href')) return 'link';
    if (tag === 'BUTTON') return 'button';
    if (tag === 'SELECT') return 'combobox';
    if (tag === 'TEXTAREA') return 'textbox';
    if (tag === 'INPUT') {
      const t = el.type;
      if (t === 'hidden') return null;
      if (t === 'password') return 'password';
      if (['button', 'submit', 'reset', 'image'].includes(t)) return 'button';
      if (t === 'checkbox' || t === 'radio' || t === 'file') return t;
      if (t === 'search') return 'searchbox';
      return 'textbox';
    }
    const role = (el.getAttribute('role') || '').trim().toLowerCase();
    if (ROLES.has(role)) return role;
    const ce = el.getAttribute('contenteditable');
    if (ce !== null && ce !== 'false' && el.isContentEditable) return 'textbox';
    return null;
  };
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    if (!(r.width > 0 && r.height > 0)) return false;
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return false;
    return !el.closest('[aria-hidden="true"]');
  };
  const resolve = (t) => {
    if (t && typeof t.Ref === 'string') {
      const w = S.els.get(t.Ref);
      const el = w && w.deref();
      return el && el.isConnected ? { el } : { error: 'stale' };
    }
    if (t && typeof t.Selector === 'string') {
      let el;
      try {
        el = document.querySelector(t.Selector);
      } catch (_) {
        return { error: 'badselector' };
      }
      return el ? { el } : { error: 'noselector' };
    }
    return { error: 'badtarget' };
  };
  // `unknown`: the element could host a closed shadow tree holding the real focus;
  // Rust asks CDP (`DOM.describeNode`, pierce) before trusting it.
  const active = () => {
    const a = deep();
    return {
      field: a ? field(a) : { tag: 'none' },
      frame: isFrame(a),
      unknown: !!a && !a.shadowRoot && (a.tagName.includes('-') || HOSTABLE.has(a.tagName)),
      desc: desc(a),
    };
  };
  const hitTest = (el, x, y) => {
    const hit = document.elementFromPoint(x, y);
    const lab = hit && hit.closest && hit.closest('label');
    const ok = !!hit && !(isFrame(hit) && hit !== el)
      && (hit === el || el.contains(hit) || (!!lab && lab.control === el));
    return { ok, x, y, cover: desc(hit) };
  };

  const ops = {
    snapshot() {
      const items = [];
      let more = false;
      const all = document.querySelectorAll(
        'a[href],button,input,textarea,select,iframe,frame,[role],[contenteditable]');
      for (const el of all) {
        const k = kind(el);
        if (!k || !visible(el)) continue;
        if (items.length >= MAX_ELEMENTS) {
          more = true;
          break;
        }
        const it = { ref: refOf(el), kind: k, name: nameOf(el), field: field(el) };
        if (k === 'link') it.href = String(el.href).slice(0, 2048);
        if (k === 'checkbox' || k === 'radio' || k === 'switch') {
          it.checked = el.tagName === 'INPUT' ? el.checked : el.getAttribute('aria-checked') === 'true';
        }
        if (el.tagName === 'SELECT') {
          const o = el.selectedOptions[0];
          it.value = o ? cap(o.text, 80) : '';
          it.options = [...el.options].slice(0, 25).map((o) => cap(o.text, 80));
        } else if (editable(el) && it.field.input_type !== 'password') {
          it.value = cap(el.isContentEditable ? el.innerText : el.value, 80);
        }
        items.push(it);
      }
      return { title: document.title, url: location.href, items, more };
    },
    // Read-only look at a target: nothing on the page runs.
    info(a) {
      const r = resolve(a.target);
      if (r.error) return r;
      return { field: field(r.el), desc: desc(r.el), editable: editable(r.el), frame: isFrame(r.el) };
    },
    // Focus the target (page focus handlers run inside), then report what has focus.
    focus(a) {
      const r = resolve(a.target);
      if (r.error) return r;
      S.typing = r.el;
      r.el.focus();
      return { same: deep() === r.el, ...active() };
    },
    // Write: aim at whatever has focus now.
    adopt() {
      const a = deep();
      S.typing = a && a !== document.body ? a : null;
      return { editable: editable(S.typing), ...active() };
    },
    // Still aimed at the same, connected element?
    still() {
      const t = S.typing;
      return { same: !!t && t.isConnected && deep() === t, ...active() };
    },
    // Press: remember what has focus, to notice a steal during the key press.
    active() {
      S.typing = deep();
      return active();
    },
    // The focused element itself (by reference), for `DOM.describeNode`.
    deepEl: () => deep(),
    select(a) {
      const t = S.typing;
      if (!t || !t.isConnected || deep() !== t || t.tagName !== 'SELECT') {
        return { error: 'focus' };
      }
      const o = [...t.options].find((o) => o.value === a.value || collapse(o.text) === a.value);
      if (!o) return { error: 'nooption' };
      t.value = o.value;
      t.dispatchEvent(new Event('input', { bubbles: true }));
      t.dispatchEvent(new Event('change', { bubbles: true }));
      return { ok: true };
    },
    // Scrolls the target to the centre, lets one frame render, then hit-tests its centre.
    async point(a) {
      const r = resolve(a.target);
      if (r.error) return r;
      const el = r.el;
      if (isFrame(el)) return { error: 'frame' };
      if (el.tagName === 'INPUT' && el.type === 'file') return { error: 'file' };
      el.scrollIntoView({ block: 'center', inline: 'center' });
      await new Promise((done) => {
        requestAnimationFrame(() => done());
        setTimeout(done, 100);
      });
      if (!el.isConnected) return { error: 'stale' };
      const b = el.getBoundingClientRect();
      const x = b.left + b.width / 2;
      const y = b.top + b.height / 2;
      if (!(b.width > 0 && b.height > 0) || x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) {
        return { error: 'offscreen', desc: desc(el) };
      }
      return hitTest(el, x, y);
    },
    // Re-run right before the button goes down, after the pointer has moved there.
    hit(a) {
      const r = resolve(a.target);
      if (r.error) return r;
      return hitTest(r.el, a.x, a.y);
    },
    scroll(a) {
      if (a.target) {
        const r = resolve(a.target);
        if (r.error) return r;
        r.el.scrollIntoView({ block: 'center', inline: 'center' });
      } else {
        window.scrollBy(0, (a.down ? 1 : -1) * Math.round(innerHeight * 0.8));
      }
      return { ok: true };
    },
    state() {
      return { url: location.href, title: document.title };
    },
  };
  try {
    const r = ops[op](arg || {});
    return r instanceof Promise ? r.catch(() => ({ error: 'script' })) : r;
  } catch (_) {
    return { error: 'script' };
  }
})
