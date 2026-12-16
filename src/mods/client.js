// One closure per mounted Client. Only JSON crosses the surface boundary.
(render => {
  const elements = Object.create(null)
  const make = h
  for (const name of ['Box', 'Text', 'Button', 'Input', 'Select', 'Link', 'Code', 'Markdown']) {
    elements[name] = Object.freeze(({children, ...props} = {}) =>
      make(name, props, ...(children === undefined ? [] : Array.isArray(children) ? children : [children])))
  }
  Object.freeze(elements)
  let state, props, pointer, key, columns = 0, rows = 0, focused = true, reduced = false
  let scheduled = false
  const beneath = Object.freeze([])
  const timers = new Map(), posts = []
  const listen = (name, fn) => {
    if (typeof fn !== 'function') throw new TypeError(name + ' takes a function')
    return fn
  }
  const surface = Object.freeze({
    __proto__: null, elements,
    get state() { return state }, get columns() { return columns }, get rows() { return rows },
    get beneath() { return beneath }, get isWindowFocused() { return focused }, get isMotionReduced() { return reduced },
    setState(next) { state = next; scheduled = true },
    onPointer(fn) {
      pointer = listen('onPointer', fn)
      return () => { if (pointer === fn) pointer = undefined }
    },
    onKey(fn) {
      key = listen('onKey', fn)
      return () => { if (key === fn) key = undefined }
    },
    every(ms, fn) {
      listen('every', fn)
      const interval = Math.max(16, Number.isFinite(ms) ? ms : 0)
      const timer = { interval, at: Date.now() + interval }
      timers.set(timer, fn)
      return () => timers.delete(timer)
    },
    post(data) {
      const text = JSON.stringify(data)
      if (typeof text !== 'string') throw new TypeError('post takes plain data, not ' + typeof data)
      posts.push(JSON.parse(text))
    },
  })
  function exportTree(root) {
    let count = 0
    function walk(node, depth) {
      if (typeof node === 'string') return node
      if (!node || !elements[node.type] || ++count > 4096 || depth > 48) throw new Error('invalid surface tree')
      const out = { type: node.type, props: node.props }
      if (node.children) out.children = node.children.map(child => walk(child, depth + 1))
      return out
    }
    return walk(root, 0)
  }
  return (kind, arg) => {
    switch (kind) {
      case 'props': props = arg; scheduled = true; break
      case 'size': [columns, rows] = arg; scheduled = true; break
      case 'window': [focused, reduced] = arg; scheduled = true; break
      case 'pointer': pointer?.(arg); break
      case 'key': key?.(arg); break
      case 'tick': {
        const now = Date.now()
        for (const [timer, fn] of timers) if (timer.at <= now) {
          timer.at = now + timer.interval
          fn()
        }
      }
    }
    let tree
    if (scheduled) {
      scheduled = false
      tree = exportTree(render(props, surface))
    }
    let wait = scheduled ? 16 : Infinity
    for (const timer of timers.keys()) wait = Math.min(wait, timer.at - Date.now())
    return JSON.stringify({ tree, wait, pointer: !!pointer, key: !!key, posts: posts.splice(0) })
  }
})
