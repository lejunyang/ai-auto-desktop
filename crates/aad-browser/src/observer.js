(() => {
  if (globalThis.__aadCdp?.version === 3) return true;
  globalThis.__aadCdp?.stop?.();
  const binding = '__AAD_BINDING__';
  const documentId = globalThis.crypto?.randomUUID?.() || String(Date.now()) + Math.random();
  const ids = new WeakMap();
  let nextId = 0, sequence = 0, dropped = 0, dirty = true;
  // Press/activation/edit intents are evidence, not actions: they never add a
  // step, but let a request seen between press and completion bind to the
  // action that concludes it.
  let pointerIntent, keyIntent, editIntent;
  const queue = [], listeners = [];
  const id = el => { if (!ids.has(el)) ids.set(el, ++nextId); return String(ids.get(el)); };
  /*AAD_NAMING*/
  const label = el => (el.getAttribute?.('aria-label') ||
    Array.from(el.labels || []).map(l => l.innerText || l.textContent || '').join(' ') ||
    el.getAttribute?.('title') || el.getAttribute?.('placeholder') ||
    (['INPUT','TEXTAREA','SELECT'].includes(el.tagName) ? el.id : (el.innerText || el.textContent)) || '').trim().replace(/\s+/g, ' ').slice(0, 180);
  const role = el => el.getAttribute?.('role') || ({BUTTON:'button',A:'link',INPUT:el.type==='checkbox'?'checkbox':'textbox',TEXTAREA:'textbox',SELECT:'combobox',IMG:'img',CANVAS:'canvas',DIALOG:'dialog',OUTPUT:'status'}[el.tagName] || el.tagName?.toLowerCase());
  const protectedField = el => el.tagName === 'INPUT' && ['password','file','hidden'].includes((el.type || '').toLowerCase());
  const element = el => ({
    node_id: id(el), role: role(el), name: label(el), tag: el.tagName?.toLowerCase(),
    locator: {role:role(el),name:label(el),id:el.id || null,test_id:el.getAttribute?.('data-testid') || null},
    // The role and name the control session finds it by, for replaying the step.
    control: {role:roleOf(el),name:labelOf(el)},
    enabled: !el.disabled && el.getAttribute?.('aria-disabled') !== 'true',
    selected: el.getAttribute?.('aria-selected'), expanded: el.getAttribute?.('aria-expanded'),
    checked: typeof el.checked === 'boolean' ? el.checked : el.getAttribute?.('aria-checked'),
    protected: protectedField(el),
    value: protectedField(el) ? null : (el.value == null ? null : String(el.value).slice(0, 500)),
    value_truncated: !protectedField(el) && String(el.value || '').length > 500,
    href: el.href || null, src: ['IMG','CANVAS'].includes(el.tagName) ? (el.currentSrc || el.src || null) : null
  });
  const describe = el => {
    const target = element(el);
    const container=el.parentElement?.closest('tr[aria-label], [role="row"][aria-label], form[aria-label], section[aria-label], dialog[aria-label], [role="group"][aria-label]');
    if(container && labelOf(container)) target.control.within={role:roleOf(container),name:labelOf(container)};
    return target;
  };
  const emit = (kind, el, value = null, trusted = false, domEvent = kind, target = describe(el), extra = null) => {
    const event = {kind, ...target, tag:el.isContentEditable ? 'contenteditable' : target.tag, label:target.name, type:el.type || null,
      value, truncated: value != null && value.length > 500,
      url:location.href, document_id:documentId, sequence:++sequence,
      at_ms:Date.now(), monotonic_ms:performance.now(), time_origin_ms:performance.timeOrigin, trusted, dom_event:domEvent};
    if (extra) Object.assign(event, extra);
    // A completion event names the press/activation/edit it concludes, so the
    // recorder can bind a request seen before the click without a second step.
    if (!event.intent_kind && event.intent_sequence == null) {
      const candidates = kind === 'click' ? [pointerIntent, keyIntent]
        : kind === 'enter' ? [keyIntent]
        : kind === 'file_activation' ? [pointerIntent, keyIntent]
        : (kind === 'input' || kind === 'submit') ? [editIntent] : [];
      const active = candidates.find(a => a && a.element === el);
      if (active) event.intent_sequence = active.sequence;
    }
    if (event.value != null) event.value = event.value.slice(0,500);
    if (binding && typeof globalThis[binding] === 'function') {
      globalThis[binding](JSON.stringify(event));
    } else {
      const previous = queue[queue.length-1];
      // Only adjacent edits of the SAME DOM element are one editing segment.
      if (kind === 'input' && previous?.kind === 'input' && previous.node_id === event.node_id) {
        queue[queue.length-1] = event;
      } else {
        if (queue.length === 512) { queue.shift(); dropped++; }
        queue.push(event);
      }
    }
    dirty = true;
    return event.sequence;
  };
  // Keep the actual EventTarget with each handler. Most DOM events bubble to
  // document, but `message` dispatches to Window only, so cleanup has to remove
  // the listener from the target it was added to.
  const listen = (target, name, handler) => { target.addEventListener(name, handler, true); listeners.push([target,name,handler]); };
  const targetOf = event => (event.composedPath?.()[0] || event.target);
  // Resolve the element a press will act on, including a label's control, so an
  // intent and its completion name the same node.
  const intentTarget = event => {
    const origin = targetOf(event);
    const label = origin?.closest?.('label');
    const field = (!origin?.closest?.('button,a,input,select,textarea') && label?.control) || null;
    return field || origin?.closest?.('button,a,input,select,textarea,[role="button"],[role="tab"],[tabindex]') || origin;
  };
  const textEntry = el => el?.isContentEditable || el?.tagName === 'TEXTAREA' ||
    (el?.tagName === 'INPUT' && !['button','submit','reset','checkbox','radio','file','image'].includes(String(el.type||'text').toLowerCase()));
  const startIntent = (kind, el, domEvent) => ({
    element: el, kind,
    sequence: emit('intent', el, null, true, domEvent, describe(el), {intent_kind:kind, phase:'begin'})
  });
  const abortIntent = (intent, domEvent) => {
    if (!intent) return;
    emit('intent', intent.element, null, true, domEvent, describe(intent.element),
      {intent_kind:intent.kind, phase:'aborted', intent_sequence:intent.sequence});
  };
  const canvasObjects = /*AAD_CANVAS*/null;
  const isFile = el => el?.tagName === 'INPUT' && el.type === 'file';
  const fileTargets = new WeakMap();
  const usedFileTargets = new WeakSet();
  let activation, enter;
  if (binding) listen(document, binding + '_save', event => {
    const match = /^(start|selected|cancel|failed):([1-9][0-9]{0,14})$/.exec(event.detail);
    if (!match) return;
    globalThis[binding](JSON.stringify({kind:'save_picker',phase:match[1],call:match[2],
      document_id:documentId,trigger_sequence:activation?.event.isTrusted && activation.event.eventPhase
        ? activation.sequence : null}));
  });
  const describeFile = el => {
    const hidden = !el.getClientRects().length || getComputedStyle(el).visibility === 'hidden';
    if (!el.files?.length && !usedFileTargets.has(el)) fileTargets.set(el, describe(el));
    return {...(fileTargets.get(el) || {node_id:id(el),tag:'input',control:{},protected:true}),hidden};
  };
  listen(document, 'click', event => {
    const origin = targetOf(event);
    if (binding && origin?.tagName === 'CANVAS') {
      const evidence = canvasObjects?.click(origin, event, sequence + 1);
      emit('canvas_click', origin, null, event.isTrusted, 'click', {...describe(origin),canvas:evidence ?? null});
      pointerIntent = null; keyIntent = null;
      return;
    }
    const el = origin?.closest?.('button,a,input,select,[role="button"],[role="tab"],[tabindex]') || origin;
    const label = origin?.closest?.('label');
    const field = isFile(origin) ? origin : (!origin?.closest?.('button,a,input,select,textarea') && label?.control);
    // A keyboard click (detail 0) concludes a key activation, not a press.
    const intent = event.isTrusted ? (event.detail === 0 ? keyIntent : pointerIntent) : null;
    const intent_sequence = intent && intent.element === (field || el) ? intent.sequence : undefined;
    if (isFile(field)) {
      const target = describeFile(field);
      const trigger = activation?.event.eventPhase ? activation.sequence : null;
      emit('file_activation', field, null, event.isTrusted, 'click', {...target,trigger_sequence:trigger,...(intent_sequence != null ? {intent_sequence} : {})});
    } else if (el?.tagName) {
      const enter_sequence = event.isTrusted && event.detail === 0 && enter?.element === el ? enter.sequence : undefined;
      const download_link = el.tagName === 'A' && el.hasAttribute('download') && !!el.href &&
        event.button === 0 && !event.ctrlKey && !event.shiftKey && !event.altKey && !event.metaKey;
      activation = {event, sequence:emit('click', el, null, event.isTrusted, 'click',
        {...describe(el),enter_sequence,...(intent_sequence != null ? {intent_sequence} : {}),...(download_link ? {download_link:true} : {})})};
    }
    pointerIntent = null; keyIntent = null;
  });
  listen(document, 'submit', event => { if (event.target?.tagName) emit('submit', event.target, null, event.isTrusted); });
  const onInput = event => {
    const el = targetOf(event);
    if (!el?.tagName || (!['INPUT','TEXTAREA','SELECT'].includes(el.tagName) && !el.isContentEditable)) return;
    if (isFile(el)) {
      if (!event.isTrusted || !['input','cancel'].includes(event.type)) return;
      if (el.files?.length) usedFileTargets.add(el);
      const target = describeFile(el);
      const kind = event.type === 'cancel' ? 'file_cancel' : el.webkitdirectory ? 'file_directory' : !el.files?.length ? 'file_empty' : target.control.role ? 'upload' : 'file_target_unobserved';
      emit(kind, el, null, true, event.type, target);
      return;
    }
    const value = protectedField(el) ? null : String(el.isContentEditable ? (el.innerText || el.textContent || '') : (el.value || ''));
    emit('input', el, value, event.isTrusted, event.type);
  };
  listen(document, 'input', onInput); listen(document, 'change', onInput); listen(document, 'compositionend', onInput);
  listen(document, 'cancel', event => { if (isFile(targetOf(event))) onInput(event); });
  // Enter without a form submit still establishes an ordering boundary.
  listen(document, 'keydown', event => {
    const el = targetOf(event);
    enter = null;
    const newlineKey = el?.tagName === 'TEXTAREA' || el?.isContentEditable;
    const activationKey = (event.key === 'Enter' && !newlineKey) ||
      ((event.key === ' ' || event.key === 'Spacebar') && !textEntry(el));
    // Start the activation intent before the Enter completion so a request sent
    // from the same keydown can bind to it. The Enter event names the intent
    // explicitly instead of relying on a previous key's value.
    if (event.isTrusted && !event.isComposing && !event.repeat && activationKey && el?.tagName && !isFile(el)) {
      keyIntent = startIntent('activation', el, event.type);
    }
    if (event.key === 'Enter' && !event.isComposing && el?.tagName && !isFile(el)) {
      const intent_sequence = event.isTrusted && keyIntent?.element === el ? keyIntent.sequence : undefined;
      activation = {event, sequence:emit('enter', el, null, event.isTrusted, 'enter', describe(el),
        intent_sequence != null ? {intent_sequence} : null)};
      if (event.isTrusted) enter = {element:el,sequence:activation.sequence};
    }
  });
  listen(document, 'keyup', event => { if (event.key === 'Enter') enter = null; });
  // Press intent starts before the action handler runs, so a request sent from
  // pointerdown can still bind to the click that concludes it.
  const beginPress = event => {
    if (!event.isTrusted) return;
    const el = intentTarget(event);
    if (el?.tagName) pointerIntent = startIntent('pointer', el, event.type);
  };
  if (typeof PointerEvent === 'function') {
    listen(document, 'pointerdown', beginPress);
    listen(document, 'pointercancel', event => {
      if (!event.isTrusted) return;
      abortIntent(pointerIntent, event.type);
      pointerIntent = null;
    });
  } else {
    listen(document, 'mousedown', beginPress);
  }
  // Edit intent covers the first keystroke of an editing segment. Later input
  // events reuse it, so the recorder still merges them into one step.
  listen(document, 'beforeinput', event => {
    if (!event.isTrusted) return;
    const el = targetOf(event);
    if (!el?.tagName || isFile(el)) return;
    if (!['INPUT','TEXTAREA','SELECT'].includes(el.tagName) && !el.isContentEditable) return;
    if (editIntent?.element !== el) editIntent = startIntent('edit', el, event.type);
  });
  listen(document, 'blur', event => { if (editIntent?.element === targetOf(event)) editIntent = null; });
  // The receiving window and the sending window are different sides of a
  // message. Report their relationship so the recorder can require a real
  // cross-window delivery instead of treating any nearby message as support.
  // A cross-origin source throws on property access; that itself proves the
  // sender is a different window.
  const windowRelation = source => {
    if (source == null) return 'unavailable';
    if (source === globalThis) return 'same_window';
    try {
      if (source.parent === globalThis) return 'child_window';
      if (globalThis.parent === source) return 'parent_window';
    } catch (_) { return 'cross_origin'; }
    return 'other_window';
  };
  // Passive cross-frame message receipt: never read message data and never wrap
  // postMessage. Only receive time and a verifiable source relationship are kept.
  // `message` dispatches to Window only, so this listener lives on the window.
  listen(globalThis, 'message', event => {
    if (!event.isTrusted) return;
    const el = document.body || document.documentElement;
    if (!el) return;
    const source_status = windowRelation(event.source);
    // Same-origin senders may expose the recorder identity of the sending
    // document. Cross-origin senders throw; leave it absent rather than guess.
    let source_document_id;
    try { source_document_id = event.source?.__aadCdp?.documentId; } catch (_) {}
    emit('message', el, null, true, 'message',
      {node_id:null,role:null,name:'',tag:null,control:{},protected:true,value:null},
      {origin:event.origin, source_status, ...(source_document_id ? {source_document_id} : {})});
  });
  const observer = typeof MutationObserver === 'function' ? new MutationObserver(() => { dirty = true; }) : null;
  if (binding) observer?.observe(document, {subtree:true,childList:true,attributes:true,characterData:true});
  const snapshot = () => {
    const nodes = [], roots = [document];
    let scanned = 0, truncated = false;
    for (let r=0; r<roots.length && r<64; r++) {
      const walker = document.createTreeWalker(roots[r], NodeFilter.SHOW_ELEMENT);
      let el;
      while ((el=walker.nextNode())) {
        if (++scanned > 10000) { truncated=true; break; }
        if (el.shadowRoot) roots.push(el.shadowRoot);
        const semantic=el.matches('button,a,input,textarea,select,[role],[aria-live],dialog,output,h1,h2,h3,img,canvas,td,th,dt,dd,label,p,[data-testid]');
        const leaf=!el.children.length && !['SCRIPT','STYLE','NOSCRIPT','OPTION'].includes(el.tagName) && (el.textContent || '').trim();
        if (!semantic && !leaf) continue;
        const file = isFile(el) ? describeFile(el) : null;
        if (file ? file.hidden : !el.getClientRects().length || getComputedStyle(el).visibility === 'hidden') continue;
        const rect=el.getBoundingClientRect();
        if (rect.bottom<0 || rect.right<0 || rect.top>innerHeight || rect.left>innerWidth) continue;
        if (nodes.length >= 100) { truncated=true; break; }
        if (el.tagName === 'CANVAS') canvasObjects?.prime(el);
        nodes.push(file || element(el));
      }
      if (truncated) break;
    }
    dirty = false;
    return {document_id:documentId,url:location.href,title:document.title,nodes,truncated};
  };
  globalThis.__aadCdp = {
    version:3, installed:true, documentId, snapshot, isDirty:()=>dirty,
    canvasProof:canvasObjects?.proof,
    take:()=>queue.splice(0),
    takeReport:()=>{ const report={events:queue.splice(0),dropped}; dropped=0; return report; },
    stop:()=>{ if (binding) document.dispatchEvent(new Event(binding + '_save_stop')); for (const [target,name,fn] of listeners) target.removeEventListener(name,fn,true); observer?.disconnect(); canvasObjects?.stop(); queue.length=0; delete globalThis.__aadCdp; }
  };
  return true;
})()
