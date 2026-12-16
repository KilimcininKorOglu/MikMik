// The JSX runtime a hooks module draws with: `h` (the `@jsx h` factory) and
// `Fragment` (`@jsxFrag Fragment`), and what `$.ui.resolve(e)`'s tags build
// through. Ported as written from 2.1.337's `IFi` (chunk @324727116, run by
// `Lt()` @324769002 in one context for the process, so every module's
// presses share one counter). An element is plain data: `{ type, props,
// children }`, a pressable one carrying `press: { plugin, handle }` and its
// closure, which stays on this side.
(() => {
  'use strict'
  const INTRINSIC = { Box: 'Box', Text: 'Text' }
  let pressCounter = 0
  const flatten = (children, into) => {
    for (const child of children) {
      if (child === null || child === undefined || typeof child === 'boolean') {
        continue
      }
      if (Array.isArray(child)) {
        flatten(child, into)
      } else {
        into.push(typeof child === 'number' ? String(child) : child)
      }
    }
  }
  function Fragment(props) {
    return {
      type: 'Box',
      props: { flexDirection: 'column' },
      children: props.children ?? [],
    }
  }
  function hoverOf(tag, props) {
    const hover = props?.hover
    if (hover === undefined || hover === null) return undefined
    if (typeof hover !== 'object' || Array.isArray(hover)) {
      throw new Error(
        'JSX element <' + tag + '> hover is an object of style props ' +
          '({ borderColor: "cyan" }), applied while the pointer is over the ' +
          'nearest keyed Box',
      )
    }
    return { ...hover }
  }
  function autoFocusOf(tag, key, props) {
    const autoFocus = props?.autoFocus
    if (autoFocus !== undefined && autoFocus !== true) {
      throw new Error(
        'JSX element <' + tag + ' key="' + key + '"> autoFocus is true or ' +
          'absent',
      )
    }
    return autoFocus
  }
  const isRun = node => typeof node === 'string' || node?.type === 'Text'
  // A Button's label when none is given: one run of text as written, or in
  // a card each run and each picture's alt, a space apart.
  function buttonText(children, isCard) {
    const parts = children.map(child =>
      typeof child === 'string'
        ? child
        : child?.props?.display === 'none' ? ''
        : Array.isArray(child?.children)
          ? buttonText(child.children, !isRun(child))
          : isRun(child) ? '' : String(child?.props?.alt ?? ''))
    return isCard
      ? parts.map(part => part.trim()).filter(Boolean).join(' ')
      : parts.join('')
  }
  // The first child of a Button, however deep, that it cannot hold, as a
  // refusal names it; undefined when there is none.
  function strayInButton(children) {
    for (const child of children) {
      if (typeof child === 'string') continue
      const type = child?.type
      if (typeof type !== 'string') return 'a child that is no element'
      if (type === 'engine') return 'an engine node'
      if (!['Text', 'Box', 'Image', 'Svg'].includes(type)) {
        return '<' + type + '>'
      }
      if (child.props?.isInteractive) return 'an interactive <Svg>'
      const stray = Array.isArray(child.children)
        ? strayInButton(child.children)
        : undefined
      if (stray !== undefined) return stray
    }
    return undefined
  }
  function button(props, children) {
    const { onPress, hotkey, action, plain, dimColor, variant, role } =
      props ?? {}
    const hover = hoverOf('Button', props)
    const isChildTheLabel =
      props?.label === undefined &&
      children.length === 1 &&
      typeof children[0] === 'string'
    const held = isChildTheLabel ? [] : children
    const label =
      props?.label ??
      (children.length === 0
        ? undefined
        : buttonText(children, !children.every(isRun)))
    const key = props?.key ?? (held.length === 0 ? label : props?.label)
    if (typeof label !== 'string') {
      throw new Error(
        'JSX element <Button> needs a label: the label prop, or children',
      )
    }
    if (typeof key !== 'string' || key === '') {
      throw new Error(
        'JSX element <Button> needs a key: its address, what e.element ' +
          'carries at ui.press (the label when absent; a Button of other ' +
          'children than one string has a label or a key)',
      )
    }
    if (typeof onPress !== 'function') {
      throw new Error(
        'JSX element <Button key="' + key + '"> needs an onPress function',
      )
    }
    const stray = strayInButton(held)
    if (stray !== undefined) {
      throw new Error(
        'JSX element <Button key="' + key + '"> holds strings, Text, Box, ' +
          'Image and a still Svg, not ' + stray,
      )
    }
    if (
      hotkey !== undefined &&
      (typeof hotkey !== 'string' || !/^[!-@[-~]$/.test(hotkey))
    ) {
      throw new Error(
        'JSX element <Button key="' + key + '"> hotkey must be one digit ' +
          '0-9, one lowercase letter a-z or one ASCII punctuation mark ' +
          '(/ ? . [ -)',
      )
    }
    if (action !== undefined && (typeof action !== 'string' || action === '')) {
      throw new Error(
        'JSX element <Button key="' + key + '"> action is a string naming ' +
          "one of the engine's keybinding actions (app:cycleDiffBase)",
      )
    }
    if (plain !== undefined && plain !== true) {
      throw new Error(
        'JSX element <Button key="' + key + '"> plain is true or absent',
      )
    }
    if (dimColor !== undefined && typeof dimColor !== 'boolean') {
      throw new Error(
        'JSX element <Button key="' + key + '"> dimColor is a boolean or ' +
          'absent',
      )
    }
    if (
      variant !== undefined &&
      variant !== 'primary' &&
      variant !== 'secondary'
    ) {
      throw new Error(
        'JSX element <Button key="' + key + '"> variant is "primary", ' +
          '"secondary" or absent',
      )
    }
    if (role !== undefined && role !== 'dismiss') {
      throw new Error(
        'JSX element <Button key="' + key + '"> role is "dismiss" or absent',
      )
    }
    const autoFocus = autoFocusOf('Button', key, props)
    const buttonProps = { key, label }
    if (hotkey !== undefined) {
      buttonProps.hotkey = hotkey
    }
    if (action !== undefined) {
      buttonProps.action = action
    }
    if (plain === true) {
      buttonProps.plain = true
    }
    if (dimColor !== undefined) {
      buttonProps.dimColor = dimColor
    }
    if (variant !== undefined) {
      buttonProps.variant = variant
    }
    if (role !== undefined) {
      buttonProps.role = role
    }
    if (autoFocus === true) {
      buttonProps.autoFocus = true
    }
    return {
      type: 'Button',
      props: buttonProps,
      ...(hover !== undefined && { hover }),
      press: { plugin: '', handle: ++pressCounter },
      onPress,
      ...(held.length > 0 && { children: held }),
    }
  }
  function input(props, children) {
    const {
      key, label, placeholder, value, submitLabel, rows, onInput, onSubmit,
    } = props ?? {}
    if (typeof key !== 'string' || key === '') {
      throw new Error(
        'JSX element <Input> needs a key: its address, what e.element ' +
          'carries at ui.input',
      )
    }
    if (typeof onSubmit !== 'function') {
      throw new Error(
        'JSX element <Input key="' + key + '"> needs an onSubmit function',
      )
    }
    if (onInput !== undefined && typeof onInput !== 'function') {
      throw new Error(
        'JSX element <Input key="' + key + '"> onInput is a function or ' +
          'absent',
      )
    }
    if (children.length > 0) {
      throw new Error(
        'JSX element <Input key="' + key + '"> is a leaf: it takes no children',
      )
    }
    const inputProps = { key }
    for (const [name, text] of Object.entries({
      label, placeholder, value, submitLabel,
    })) {
      if (text === undefined) continue
      if (typeof text !== 'string') {
        throw new Error(
          'JSX element <Input key="' + key + '"> ' + name + ' must be a string',
        )
      }
      inputProps[name] = text
    }
    if (rows !== undefined) {
      if (!Number.isSafeInteger(rows) || rows < 1) {
        throw new Error(
          'JSX element <Input key="' + key + '"> rows is a whole number, ' +
            '1 or more, or absent',
        )
      }
      inputProps.rows = rows
    }
    if (autoFocusOf('Input', key, props) === true) {
      inputProps.autoFocus = true
    }
    if (props.takesTyping !== undefined) {
      inputProps.takesTyping = props.takesTyping
    }
    return {
      type: 'Input',
      props: inputProps,
      press: { plugin: '', handle: ++pressCounter },
      onEvent: e =>
        e.kind === 'submit'
          ? onSubmit(e.value, e)
          : onInput === undefined
            ? undefined
            : onInput(e.value, e),
    }
  }
  function select(props, children) {
    const { key, label, options, value, onSelect } = props ?? {}
    if (typeof key !== 'string' || key === '') {
      throw new Error(
        'JSX element <Select> needs a key: its address, what e.element ' +
          'carries at ui.select',
      )
    }
    if (typeof onSelect !== 'function') {
      throw new Error(
        'JSX element <Select key="' + key + '"> needs an onSelect function',
      )
    }
    if (!Array.isArray(options) || options.length === 0) {
      throw new Error(
        'JSX element <Select key="' + key + '"> needs options, a ' +
          'non-empty array of { value, label? }',
      )
    }
    if (children.length > 0) {
      throw new Error(
        'JSX element <Select key="' + key + '"> is a leaf: it takes no ' +
          'children',
      )
    }
    const selectProps = { key, options: [] }
    for (const option of options) {
      const isOption =
        typeof option === 'object' && option !== null &&
        typeof option.value === 'string' &&
        (option.label === undefined || typeof option.label === 'string')
      if (!isOption) {
        throw new Error(
          'JSX element <Select key="' + key + '"> options are ' +
            '{ value: string, label?: string }',
        )
      }
      selectProps.options.push(
        option.label === undefined
          ? { value: option.value }
          : { value: option.value, label: option.label },
      )
    }
    for (const [name, text] of Object.entries({ label, value })) {
      if (text === undefined) continue
      if (typeof text !== 'string') {
        throw new Error(
          'JSX element <Select key="' + key + '"> ' + name +
            ' must be a string',
        )
      }
      selectProps[name] = text
    }
    if (autoFocusOf('Select', key, props) === true) {
      selectProps.autoFocus = true
    }
    return {
      type: 'Select',
      props: selectProps,
      press: { plugin: '', handle: ++pressCounter },
      onEvent: e => onSelect(e.value, e),
    }
  }
  function svg(props, children) {
    const { source, alt, width, height, isInteractive } = props ?? {}
    if (typeof source !== 'string' || typeof alt !== 'string') {
      throw new Error(
        'JSX element <Svg> needs source (the SVG markup) and alt, both ' +
          'strings',
      )
    }
    if (children.length > 0) {
      throw new Error('JSX element <Svg> is a leaf: it takes no children')
    }
    const svgProps = { source, alt }
    if (width !== undefined) svgProps.width = width
    if (height !== undefined) svgProps.height = height
    if (isInteractive !== undefined) svgProps.isInteractive = isInteractive
    return { type: 'Svg', props: svgProps }
  }
  function progress(props, children) {
    const { label, value, max, valueText, color } = props ?? {}
    if (typeof label !== 'string') {
      throw new Error('JSX element <Progress> needs label, a string (what is being done)')
    }
    if (children.length > 0) {
      throw new Error('JSX element <Progress> is a leaf: it takes no children')
    }
    const progressProps = { label }
    if (value !== undefined) progressProps.value = value
    if (max !== undefined) progressProps.max = max
    if (valueText !== undefined) progressProps.valueText = valueText
    if (color !== undefined) progressProps.color = color
    return { type: 'Progress', props: progressProps }
  }
  function code(props, children) {
    const { source } = props ?? {}
    if (typeof source !== 'string') {
      throw new Error('JSX element <Code> needs source, a string (the code)')
    }
    if (children.length > 0) {
      throw new Error('JSX element <Code> is a leaf: it takes no children')
    }
    const codeProps = { source }
    for (const name of ['language', 'path', 'startLine', 'format', 'wrap']) {
      if (props[name] !== undefined) codeProps[name] = props[name]
    }
    return { type: 'Code', props: codeProps }
  }
  function markdown(props, children) {
    const { key, text, dimColor, onLinkPress, pressableLinks } = props ?? {}
    if (typeof text !== 'string') {
      throw new Error(
        'JSX element <Markdown> needs text, a string (the markdown)',
      )
    }
    if (key !== undefined && (typeof key !== 'string' || key === '')) {
      throw new Error('JSX element <Markdown> key is a non-empty string')
    }
    const named =
      key === undefined ? '<Markdown>' : '<Markdown key="' + key + '">'
    if (children.length > 0) {
      throw new Error(
        'JSX element ' + named + ' is a leaf: it takes no children (the ' +
          'markdown is its text prop)',
      )
    }
    if (dimColor !== undefined && typeof dimColor !== 'boolean') {
      throw new Error(
        'JSX element ' + named + ' dimColor is a boolean or absent',
      )
    }
    if (onLinkPress !== undefined && typeof onLinkPress !== 'function') {
      throw new Error(
        'JSX element ' + named + ' onLinkPress is a function or absent',
      )
    }
    if (onLinkPress !== undefined && key === undefined) {
      throw new Error(
        'JSX element <Markdown> with onLinkPress needs a key: its address, ' +
          'what e.element carries at ui.press',
      )
    }
    if (pressableLinks !== undefined && onLinkPress === undefined) {
      throw new Error(
        'JSX element ' + named + ' pressableLinks names the links ' +
          'onLinkPress answers; without onLinkPress no link is pressable',
      )
    }
    const isLinkList =
      pressableLinks === undefined ||
      (Array.isArray(pressableLinks) &&
        pressableLinks.every(href => typeof href === 'string' && href !== ''))
    if (!isLinkList) {
      throw new Error(
        'JSX element ' + named + ' pressableLinks is a list of hrefs ' +
          '(non-empty strings) or absent',
      )
    }
    const markdownProps = { text }
    if (key !== undefined) markdownProps.key = key
    if (dimColor !== undefined) markdownProps.dimColor = dimColor
    if (pressableLinks !== undefined) {
      markdownProps.pressableLinks = [...pressableLinks]
    }
    if (onLinkPress === undefined) {
      return { type: 'Markdown', props: markdownProps }
    }
    return {
      type: 'Markdown',
      props: markdownProps,
      press: { plugin: '', handle: ++pressCounter },
      onEvent: e => onLinkPress(e.link, e),
    }
  }
  function client(props, children) {
    const { module, key, props: data, width, height, flexGrow } = props ?? {}
    if (typeof module !== 'string' || module === '') {
      throw new Error(
        'JSX element <Client> needs module, a string literal: the path of ' +
          'the surface module that draws it, relative to this file ' +
          '("./board.tsx")',
      )
    }
    if (typeof key !== 'string' || key === '') {
      throw new Error(
        'JSX element <Client module="' + module + '"> needs a key: its ' +
          'address, what e.element carries at ui.message',
      )
    }
    if (children.length > 0) {
      throw new Error(
        'JSX element <Client key="' + key + '"> is a leaf: it takes no ' +
          'children (the surface module draws its inside)',
      )
    }
    const clientProps = { key, module }
    if (data !== undefined) clientProps.props = data
    if (width !== undefined) clientProps.width = width
    if (height !== undefined) clientProps.height = height
    if (flexGrow !== undefined) clientProps.flexGrow = flexGrow
    if (autoFocusOf('Client', key, props)) clientProps.autoFocus = true
    return { type: 'Client', props: clientProps, client: { plugin: '' } }
  }
  function raster(props, children) {
    const { key, columns, rows, cells } = props ?? {}
    if (typeof key !== 'string' || key === '') {
      throw new Error(
        'JSX element <Raster> needs a key: its address, what $.ui.blit ' +
          'names to repaint it',
      )
    }
    if (!Number.isInteger(columns) || !Number.isInteger(rows)) {
      throw new Error(
        'JSX element <Raster key="' + key + '"> needs columns and rows, ' +
          'whole numbers of terminal cells',
      )
    }
    if (typeof cells !== 'string') {
      throw new Error(
        'JSX element <Raster key="' + key + '"> needs cells, the base64 ' +
          'of columns * rows 12-byte cells (RasterProps)',
      )
    }
    if (children.length > 0) {
      throw new Error(
        'JSX element <Raster key="' + key + '"> is a leaf: it takes no ' +
          'children',
      )
    }
    return {
      type: 'Raster',
      props: { key, columns, rows, cells },
      raster: { plugin: '' },
    }
  }
  function image(props, children) {
    const { source, columns, rows, alt, key } = props ?? {}
    if (typeof source !== 'object' || source === null) {
      throw new Error(
        'JSX element <Image> needs source: { png } or { rgba, width, ' +
          'height } of base64 bytes, or { file, format } or { shm, ' +
          'format, width, height } the terminal reads (ImageSource)',
      )
    }
    if (!Number.isInteger(columns) || !Number.isInteger(rows)) {
      throw new Error(
        'JSX element <Image> needs columns and rows, whole numbers of ' +
          'terminal cells',
      )
    }
    if (typeof alt !== 'string') {
      throw new Error(
        'JSX element <Image> needs alt, a string drawn where the picture ' +
          'cannot be',
      )
    }
    if (key !== undefined && (typeof key !== 'string' || key === '')) {
      throw new Error(
        'JSX element <Image> key is a non-empty string, its address for ' +
          '$.ui.blit, or absent',
      )
    }
    if (children.length > 0) {
      throw new Error('JSX element <Image> is a leaf: it takes no children')
    }
    const imageProps =
      key === undefined
        ? { source, columns, rows, alt }
        : { key, source, columns, rows, alt }
    return { type: 'Image', props: imageProps, image: { plugin: '' } }
  }
  function link(props, children) {
    const { href, label } = props ?? {}
    if (typeof href !== 'string') {
      throw new Error('JSX element <Link> needs href, a string (the URL)')
    }
    if (label !== undefined && typeof label !== 'string') {
      throw new Error('JSX element <Link> label is a string or absent')
    }
    const linkProps = label === undefined ? { href } : { href, label }
    return {
      type: 'Link',
      props: linkProps,
      ...(children.length > 0 && { children }),
    }
  }
  function h(type, props, ...rest) {
    const children = []
    flatten(rest, children)
    if (typeof type === 'function') return type({ ...(props ?? {}), children })
    if (type === 'Button') return button(props, children)
    if (type === 'Input') return input(props, children)
    if (type === 'Select') return select(props, children)
    if (type === 'Svg') return svg(props, children)
    if (type === 'Progress') return progress(props, children)
    if (type === 'Link') return link(props, children)
    if (type === 'Code') return code(props, children)
    if (type === 'Markdown') return markdown(props, children)
    if (type === 'Client') return client(props, children)
    if (type === 'Raster') return raster(props, children)
    if (type === 'Image') return image(props, children)
    const intrinsic = Object.hasOwn(INTRINSIC, type)
      ? INTRINSIC[type]
      : undefined
    if (intrinsic === undefined) {
      // The tag name is the plugin's own source text, thrown in its
      // environment: the host reports it as a hook error.
      throw new Error(
        'JSX element <' + type + '> is not an element: a render hook ' +
          'draws with the table $.ui.resolve(e) returns (Box, Text, ' +
          'Button, Input, Select, Link, Code, Markdown, Client, Raster, ' +
          'Image, Svg, Progress) and what next(e) returned',
      )
    }
    const takesHover = intrinsic === 'Box' || intrinsic === 'Text'
    const hover = takesHover ? hoverOf(intrinsic, props) : undefined
    const cleaned = {}
    for (const [name, value] of Object.entries(props ?? {})) {
      if (
        name === 'ref' || name === 'children' ||
        (takesHover && name === 'hover') ||
        value === null || value === undefined
      ) {
        continue
      }
      if (name === 'key') {
        // A Box keeps its key, its hover scope's name; React's habit of a
        // number in a list is kept as its string. Elsewhere it is dropped.
        const isKept =
          intrinsic === 'Box' &&
          (typeof value === 'string' || typeof value === 'number')
        if (isKept) cleaned.key = String(value)
        continue
      }
      cleaned[name] = value
    }
    return {
      type: intrinsic,
      ...(Object.keys(cleaned).length > 0 && { props: cleaned }),
      ...(hover !== undefined && { hover }),
      ...(children.length > 0 && { children }),
    }
  }
  return { h, Fragment }
})()
