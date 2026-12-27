// Runs only in the connected Codex renderer. All storage operations go through
// that desktop's existing local app-server connection, never through a second CLI.
(() => {
  const key = "__codexToolsSessionsV1";
  const version = 9;
  if (!window.electronBridge?.sendMessageFromView) throw Error("Codex 桌面桥接不可用。");
  if (window[key] && typeof window[key].dispose !== "function") throw Error("旧版会话同步脚本需要完全退出并重启 Codex 后再连接。");
  window[key]?.dispose();
  let disposed = false;
  let pending = null;
  const sourceKinds = ["cli", "vscode", "exec", "appServer", "subAgent", "subAgentReview", "subAgentCompact", "subAgentThreadSpawn", "subAgentOther", "unknown"];
  const remaining = deadline => deadline
    ? Math.min(deadline.wall - Date.now(), deadline.monotonic - performance.now())
    : Infinity;
  // Only overlapping reads and catalog pages can arrive out of order. Drop
  // their ordering data (including deletion markers) when the last one settles.
  let sequence = 0, observing = 0;
  const latest = new Map();
  const track = async run => {
    observing++;
    try { return await run(++sequence); }
    finally { if (!--observing) latest.clear(); }
  };
  const request = (method, params, deadline, options) => method === "thread/read"
    ? track(order => send(method, params, deadline, options, order))
    : send(method, params, deadline, options);
  const send = (method, params, deadline, {view, onDispatch} = {}, readOrder) => new Promise((resolve, reject) => {
    if (disposed) throw Error("会话连接已更换，请重新确认操作范围。");
    const timeoutMs = Math.min(25000, remaining(deadline));
    if (!(timeoutMs > 0)) throw Error("会话检查已超时，请重新确认操作范围。");
    const id = crypto.randomUUID();
    // Reconciliation may predate the guard. Notify the guard active at completion,
    // including local failures that never receive an RPC response.
    const observeRead = (response) => {
      if (!readOrder) return;
      const thread = response?.result?.thread;
      const valid = !response?.error && thread && thread.id === params.threadId;
      if (!valid) pending?.observe({id: params.threadId});
      if (!thread) return;
      const summary = summarize(thread, (view?.get(thread.id) || known.get(thread.id))?.archived || false);
      pending?.observe(summary);
      if (valid) recordThread(summary, readOrder, view);
    };
    const listener = (event) => {
      const message = event.data;
      if (message?.type !== "mcp-response" || message.message?.id !== id) return;
      clearTimeout(timer);
      window.removeEventListener("message", listener);
      const response = message.message;
      observeRead(response);
      if (response.error) reject(Error(response.error.message || "Codex 会话操作失败。"));
      else resolve(response.result);
    };
    const timer = setTimeout(() => {
      window.removeEventListener("message", listener);
      observeRead();
      reject(Error("等待 Codex 响应超时；请核对会话状态后再操作。"));
    }, timeoutMs);
    window.addEventListener("message", listener);
    try {
      if (!(remaining(deadline) > 0)) throw Error("会话检查已超时，请重新确认操作范围。");
      onDispatch?.();
      window.electronBridge.sendMessageFromView({type: "mcp-request", hostId: "local", request: {id, method, params}, timeoutMs});
    } catch (error) {
      clearTimeout(timer);
      window.removeEventListener("message", listener);
      observeRead();
      reject(error);
    }
  });
  const summarize = (thread, archived) => ({
    id: thread.id, title: thread.name || thread.title || thread.preview || "未命名会话",
    fallbackTitle: thread.preview || thread.title || "未命名会话",
    preview: thread.preview,
    path: thread.path, status: thread.status,
    cwd: thread.cwd, provider: thread.modelProvider, updatedAt: thread.updatedAt,
    parent: (typeof thread.parentThreadId === 'string' ? thread.parentThreadId : null) || thread.source?.subAgent?.thread_spawn?.parent_thread_id || thread.source?.subagent?.thread_spawn?.parent_thread_id || null,
    archived,
  });
  const known = new Map();
  // Each in-flight view has its own set of already traversed ancestors.
  const scopes = new Map();
  const inactive = status => status?.type === 'idle' || status?.type === 'notLoaded';
  // A parent learned only by reconciliation is a hint, not a substitute for
  // checking the ancestry of a loaded thread. Keep it out of the wire format.
  const parentHint = Symbol();
  const recordThread = (thread, order, view, listStart) => {
    const {id, parent} = thread;
    const last = latest.get(id);
    if (last?.deleted && last.order > order) return;
    const cached = known.get(id);
    const independent = !view && !listStart;
    // A notification may have no parent, and a read cannot tell whether the
    // thread was archived. Order each field by the request that supplied it.
    const warning = listStart && last?.order >= listStart && !inactive(last.status) && inactive(thread.status);
    const duplicate = listStart && last?.catalog >= listStart && last.catalog <= order;
    const keepStatus = last?.order > order || warning;
    const keepEdge = last?.edge > order || (warning && duplicate);
    const keepCatalog = last?.catalog > order;
    // A delayed or duplicate page that disagrees with the known path cannot
    // safely detach a branch. Let a fresh page or loaded read settle it.
    const disputed = listStart && cached?.parent && cached.parent !== parent &&
      (order < sequence || duplicate || warning);
    const current = cached && (independent || keepCatalog) ? {...cached} : thread;
    current.status = keepStatus ? last.status : thread.status;
    if (cached?.parent && (keepEdge || independent || (!parent && (!listStart || disputed)))) {
      current.parent = cached.parent;
    } else current.parent = parent;
    if (disputed && parent && (!keepEdge || duplicate)) {
      current[parentHint] = current.parent === parent ? cached.parent : parent;
    } else if (keepEdge && cached?.[parentHint]) current[parentHint] = cached[parentHint];
    else if (independent && !keepEdge && parent && (parent !== cached?.parent || cached?.[parentHint])) {
      current[parentHint] = parent;
    }
    if (observing > 1 || last || (listStart && !view)) {
      latest.set(id, {
        order: keepStatus ? last.order : order, status: current.status,
        edge: keepEdge || !parent ? last?.edge : order,
        catalog: keepCatalog || !listStart ? last?.catalog : order,
      });
    }
    // A standalone read without ancestry is not proof of a root. Keep
    // loaded/list's normal metadata lookup available for that case.
    if (!independent || cached || current.parent) known.set(id, current);
    view?.set(id, current);
    return current;
  };
  const scopePage = (page, kind) => {
    const required = kind !== "catalog";
    if (required || pending) {
      const valid = Array.isArray(page?.data) &&
        (page.nextCursor == null || typeof page.nextCursor === "string") &&
        page.data.every(item => {
          const id = kind === "loaded" ? item : item?.id;
          return typeof id === "string" && id.trim();
        });
      if (!valid) {
        pending?.invalidateScope();
        if (required) throw Error("无法确认会话列表，请重新确认操作范围。");
      }
    }
    // Preserve the renderer's tolerant fallback for ordinary browsing only.
    return page.data || [];
  };
  const list = (kinds = sourceKinds, deadline, target, listed) => track(async start => {
    const output = [];
    for (const archived of [false, true]) {
      let cursor = null;
      const seen = new Set();
      do {
        const order = ++sequence;
        const page = await request("thread/list", {limit: 100, cursor, archived, sourceKinds: kinds, modelProviders: []}, deadline);
        for (const thread of scopePage(page, listed ? "descendants" : "catalog")) {
          const summary = summarize(thread, archived);
          if (listed) {
            if (listed.has(summary.id)) throw Error("派生会话列表重复，请重新确认操作范围。");
            listed.add(summary.id);
          }
          pending?.observe(summary);
          const current = recordThread(summary, order, target, start);
          if (current) output.push(current);
        }
        cursor = page.nextCursor;
        if (cursor && seen.has(cursor)) throw Error("Codex 会话分页游标重复。");
        seen.add(cursor);
      } while (cursor);
    }
    return output;
  });
  const affectedScope = async (threadId, onlyRoot = false, deadline) => {
    // Background catalog responses must never replace a guard's own observations.
    // Native lifecycle notifications still apply to every in-flight scope.
    const view = onlyRoot ? new Map() : new Map(known);
    scopes.set(view, new Set());
    try {
      return await collectScope(view, threadId, onlyRoot, deadline);
    } finally { scopes.delete(view); }
  };
  const collectScope = async (view, threadId, onlyRoot, deadline) => {
    const fresh = new Set();
    const reads = new Map();
    const read = (id) => {
      if (!reads.has(id)) reads.set(id, request("thread/read", {threadId:id, includeTurns:false}, deadline, {view}).then(result => {
        if (!result.thread || result.thread.id !== id) throw Error("Codex 会话元数据无效。");
        const thread = view.get(id);
        if (!thread) throw Error("派生会话范围已变化，请重新确认操作范围。");
        fresh.add(id);
        return thread;
      }));
      return reads.get(id);
    };
    if (!onlyRoot) {
      await list(['subAgentThreadSpawn'], deadline, view, fresh);
    }
    const loaded = new Set();
    const cursors = new Set();
    let cursor;
    do {
      const page = await request("thread/loaded/list", cursor ? {cursor} : {}, deadline);
      if (onlyRoot) {
        if (!Array.isArray(page?.data)) throw Error("无法确认已加载的会话。");
      } else {
        for (const id of scopePage(page, "loaded")) loaded.add(id);
      }
      cursor = page.nextCursor;
      if (cursor && cursors.has(cursor)) throw Error("Codex 会话分页游标重复。");
      cursors.add(cursor);
    } while (cursor);
    if (!onlyRoot) {
      // Empty loaded threads may be omitted from the native list. Reuse known
      // parents and read only missing metadata, following ancestors without cycles.
      const checked = scopes.get(view);
      for (const loadedId of loaded) {
        let id = loadedId;
        while (id && id !== threadId && !checked.has(id)) {
          let thread = view.get(id);
          if (!thread || thread[parentHint]) {
            // A notification can delete an ancestor during a later read.
            // Never reuse the deleted thread's earlier reply.
            if (reads.has(id)) throw Error("派生会话范围已变化，请重新确认操作范围。");
            thread = await read(id);
          }
          checked.add(id);
          id = thread.parent;
        }
      }
    }
    const actual = [{id:threadId, index:-1, pass:0}];
    let blockedReason = null;
    if (!onlyRoot) {
      // Each ID has one parent in this snapshot. Omitting the root's incoming edge
      // breaks any reachable cycle, including a self-reference.
      const children = new Map();
      let index = 0;
      const uncertain = new Set();
      for (const thread of view.values()) {
        const {id, parent} = thread;
        if (!parent || id === threadId) continue;
        if (thread[parentHint] && thread[parentHint] !== parent) {
          uncertain.add(parent);
          uncertain.add(thread[parentHint]);
        }
        if (!children.has(parent)) children.set(parent, []);
        children.get(parent).push({id, index:index++});
      }
      // Preserve the preview's original scan order. A child listed before
      // its parent would first have been reached on the following pass.
      for (const parent of actual) {
        if (uncertain.has(parent.id)) blockedReason = "派生会话范围已变化，请重新确认操作范围。";
        for (const child of children.get(parent.id) || []) {
          child.pass = parent.pass + (child.index < parent.index ? 1 : 0);
          actual.push(child);
        }
      }
      actual.sort((a, b) => a.pass - b.pass || a.index - b.index);
    }
    for (const {id} of actual) {
      // Omission from both lists does not supersede an active or unknown
      // descendant. Keep its status until a newer observation is available.
      const needsRead = !fresh.has(id) && (id === threadId || loaded.has(id));
      const previous = view.get(id);
      const thread = needsRead ? await read(id) : previous;
      if (!thread) throw Error("派生会话范围已变化，请重新确认操作范围。");
      if (needsRead && id !== threadId && previous?.parent !== thread.parent) {
        // The current tree was built with the previous edge.
        throw Error("派生会话范围已变化，请重新确认操作范围。");
      }
      const type = thread.status?.type;
      if (type === 'active') blockedReason = "会话或派生会话正在运行，请等待完成后再操作。";
      else if (!inactive(thread.status) && !blockedReason) blockedReason = "无法确认会话运行状态，暂不能操作。";
    }
    return {threads:actual.map(({id}) => view.get(id)), blockedReason};
  };
  const stale = () => ({dispatched:false, error:"会话检查已失效，请重新确认操作范围。"});
  // A preflight has no authority to write. Only the original CDP connection
  // can return its one-shot token in a separate, synchronous dispatch step.
  const prepareMutation = async (method, threadId, affectedIds, expiresAt = Date.now() + 29000) => {
    if (disposed || pending) return stale();
    // Wall time includes the CDP queue. A clock adjustment during the guard
    // must never extend the remaining monotonic budget.
    const budget = expiresAt - Date.now();
    if (!(budget > 0 && budget <= 29000)) return {dispatched:false, error:"会话检查已超时，请重新确认操作范围。"};
    const deadline = {wall: expiresAt, monotonic: performance.now() + budget};
    // Check immediately before mutation, including loaded but archived descendants.
    // Native archive/delete may shut down a live thread, so do not rely on them to reject it.
    // Bind each descendant to its first observed parent for this confirmation.
    // The selected root can itself belong to a different branch.
    const affected = new Map([[threadId, null]]);
    for (const id of affectedIds) affected.set(id, null);
    let changed = null;
    const observeStatus = (status) => {
      if (status?.type === 'active') changed = '会话或派生会话已开始运行，请等待完成后再操作。';
      else if (!inactive(status)) changed = '无法确认会话运行状态，暂不能操作。';
    };
    const guardListener = (event) => {
      const message = event.data;
      if (message?.type !== 'mcp-notification' || message.hostId !== 'local') return;
      if (affected.has(message.params?.threadId)) {
        if (message.method === 'turn/started') changed = '会话或派生会话已开始运行，请等待完成后再操作。';
        if (message.method === 'thread/status/changed') observeStatus(message.params.status);
        if (['thread/deleted','thread/archived','thread/unarchived'].includes(message.method)) changed = '派生会话范围已变化，请重新确认操作范围。';
      }
      if (message.method === 'thread/started') {
        const thread = summarize(message.params.thread, false);
        // A loaded branch can be reparented while another metadata read is
        // in flight. A missing intermediate parent is not proof of isolation.
        const parent = known.get(thread.parent);
        if (affected.has(thread.id) || (method !== 'thread/unarchive' && thread.parent &&
            (affected.has(thread.parent) || !parent || parent[parentHint]))) {
          changed = '派生会话范围已变化，请重新确认操作范围。';
        }
      }
    };
    const guard = {
      method, threadId, deadline, changed: () => changed,
      invalidateScope() {
        if (method !== 'thread/unarchive') changed = '派生会话范围已变化，请重新确认操作范围。';
      },
      // A concurrent catalog refresh or preview can discover activity
      // even if the renderer did not deliver a lifecycle notification.
      observe(thread) {
        if (affected.has(thread.id)) {
          if (thread.id !== threadId) {
            const parent = affected.get(thread.id);
            if (!affected.has(thread.parent) || thread.parent === thread.id ||
                (parent !== null && parent !== thread.parent)) {
              changed = '派生会话范围已变化，请重新确认操作范围。';
            } else if (parent === null) {
              affected.set(thread.id, thread.parent);
            }
          }
          observeStatus(thread.status);
        } else if (method !== 'thread/unarchive' && affected.has(thread.parent)) {
          changed = '派生会话范围已变化，请重新确认操作范围。';
        }
      },
      cancel() {
        clearTimeout(guard.timer);
        window.removeEventListener('message', guardListener);
        if (pending === guard) pending = null;
      }
    };
    pending = guard;
    guard.timer = setTimeout(guard.cancel, budget);
    window.addEventListener('message', guardListener);
    try {
      const scope = await affectedScope(threadId, method === 'thread/unarchive', deadline);
      if (scope.blockedReason) throw Error(scope.blockedReason);
      const actual = new Set();
      for (const thread of scope.threads) {
        actual.add(thread.id);
        // A concurrent read may have supplied a different parent before
        // preflight finished, even for a descendant seen only in the cache.
        guard.observe(thread);
      }
      if(actual.size!==affected.size || [...actual].some(id=>!affected.has(id))) throw Error('派生会话范围已变化，请重新确认操作范围。');
      if (changed) throw Error(changed);
      if (pending !== guard || !(remaining(deadline) > 0)) {
        guard.cancel();
        return stale();
      }
      guard.token = crypto.randomUUID();
      return {token:guard.token};
    } catch (error) {
      guard.cancel();
      return {dispatched: false, error: error.message};
    }
  };
  const commitMutation = async (token) => {
    const guard = pending;
    if (disposed || !guard || !token || token !== guard.token) return stale();
    guard.cancel();
    if (guard.changed()) return {dispatched:false, error:guard.changed()};
    const {method, threadId, deadline} = guard;
    let dispatched = false;
    try {
      const value = await request(method, {threadId}, deadline, {onDispatch: () => { dispatched = true; }});
      return {dispatched, value};
    } catch (error) { return {dispatched, error:error.message}; }
  };
  const watched = new Set(["thread/started", "thread/archived", "thread/unarchived", "thread/deleted", "thread/status/changed", "thread/name/updated", "turn/started", "turn/completed"]);
  const notificationListener = (event) => {
    const message = event.data;
    if (message?.type !== "mcp-notification" || message.hostId !== "local" || !watched.has(message.method)) return;
    const params = message.params || {};
    const data = {method: message.method, threadId: params.threadId, status: params.status};
    if (message.method === "thread/name/updated" && (typeof params.name === "string" || params.name === null)) data.name = params.name;
    if (params.thread) data.thread = summarize(params.thread, false);
    const statusChanged = message.method === 'turn/started' || message.method === 'thread/status/changed';
    const status = message.method === 'turn/started' ? {type:'active'} : params.status;
    if (observing) {
      const order = ++sequence;
      if (data.thread) latest.set(data.thread.id, {order, edge: order, catalog: order, status: data.thread.status});
      if (statusChanged && params.threadId) latest.set(params.threadId, {...latest.get(params.threadId), order, status});
      if (message.method === 'thread/deleted') latest.set(params.threadId, {order, deleted:true});
    }
    for (const target of [known, ...scopes.keys()]) {
      // Only a changed edge on a traversed path invalidates its ancestor cache.
      const checked = scopes.get(target);
      if (data.thread) {
        const {id, parent} = data.thread;
        if (checked?.has(id) && target.get(id)?.parent !== parent) checked.clear();
        target.set(id, data.thread);
      }
      const current = target.get(params.threadId);
      if (message.method === 'thread/deleted') {
        if (checked?.has(params.threadId)) checked.clear();
        target.delete(params.threadId);
      }
      if (!current) continue;
      if (statusChanged) {
        target.set(params.threadId, {...current, status});
      }
      if (message.method === 'thread/archived') current.archived = true;
      if (message.method === 'thread/unarchived') current.archived = false;
      if (message.method === 'thread/name/updated') current.title = params.name || current.fallbackTitle;
    }
    window.__codexToolsSessionEvent(JSON.stringify(data));
  };
  window.addEventListener("message", notificationListener);
  window[key] = {request, list, affectedScope, prepareMutation, commitMutation, version, dispose: () => {
    disposed = true;
    pending?.cancel();
    window.removeEventListener("message", notificationListener);
  }};
  return true;
})()
