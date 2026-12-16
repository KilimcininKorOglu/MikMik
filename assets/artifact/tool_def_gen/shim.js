// Inputs the host sets before each build, and the session state the
// reference's builders read through `de()`.
var __in = null;
var __state = {};
// `f(fn)`: a value computed on first use and kept.
function __lazy(fn) {
  let done = false;
  let value;
  return () => {
    if (!done) {
      value = fn();
      done = true;
    }
    return value;
  };
}
// The part of zod the tool's input schema is written with, producing the
// JSON Schema zod's `toJSONSchema` gives for it.
var __z = (() => {
  const MAX_SAFE = 9007199254740991;
  class S {
    constructor(kind, def) {
      this.kind = kind;
      this.def = def;
      this.isOptional = false;
      this.description = undefined;
    }
    clone(patch) {
      const c = new S(this.kind, { ...this.def, ...patch });
      c.isOptional = this.isOptional;
      c.description = this.description;
      return c;
    }
    optional() {
      const c = this.clone({});
      c.isOptional = true;
      return c;
    }
    describe(text) {
      const c = this.clone({});
      c.description = text;
      return c;
    }
    unwrap() {
      return this;
    }
    get options() {
      return this.kind === "enum" ? this.def.values : undefined;
    }
    get shape() {
      return this.kind === "object" ? this.def.shape : undefined;
    }
    min(v) {
      return this.clone({ min: v });
    }
    max(v) {
      return this.clone({ max: v });
    }
    int() {
      return this.clone({ int: true });
    }
    regex(re) {
      return this.clone({ pattern: re.source });
    }
    refine() {
      return this;
    }
    json() {
      const d = this.def;
      let j;
      switch (this.kind) {
        case "string":
          j = { type: "string" };
          if (d.min !== undefined) j.minLength = d.min;
          if (d.max !== undefined) j.maxLength = d.max;
          if (d.pattern !== undefined) j.pattern = d.pattern;
          break;
        case "number":
          j = { type: d.int ? "integer" : "number" };
          if (d.min !== undefined) j.minimum = d.min;
          else if (d.int) j.minimum = -MAX_SAFE;
          if (d.max !== undefined) j.maximum = d.max;
          else if (d.int) j.maximum = MAX_SAFE;
          break;
        case "boolean":
          j = { type: "boolean" };
          break;
        case "null":
          j = { type: "null" };
          break;
        case "any":
          j = {};
          break;
        case "enum":
          j = { type: "string", enum: [...d.values] };
          break;
        case "literal":
          j = d.values.length === 1 ? { type: typeof d.values[0], const: d.values[0] } : { type: typeof d.values[0], enum: [...d.values] };
          break;
        case "array":
          j = {};
          if (d.min !== undefined) j.minItems = d.min;
          if (d.max !== undefined) j.maxItems = d.max;
          j.type = "array";
          j.items = d.item.json();
          break;
        case "tuple":
          j = { type: "array", prefixItems: d.items.map((s) => s.json()) };
          break;
        case "record":
          j = { type: "object", propertyNames: d.key.json(), additionalProperties: d.value.json() };
          break;
        case "union":
          j = { anyOf: d.options.map((s) => s.json()) };
          break;
        case "object": {
          const properties = {};
          const required = [];
          for (const [k, s] of Object.entries(d.shape)) {
            properties[k] = s.json();
            if (!s.isOptional) required.push(k);
          }
          j = { type: "object", properties };
          if (required.length > 0) j.required = required;
          j.additionalProperties = false;
          break;
        }
        default:
          throw new Error("unknown schema kind " + this.kind);
      }
      return this.description === undefined ? j : { description: this.description, ...j };
    }
  }
  return {
    string: () => new S("string", {}),
    number: () => new S("number", {}),
    boolean: () => new S("boolean", {}),
    null: () => new S("null", {}),
    any: () => new S("any", {}),
    enum: (values) => new S("enum", { values }),
    literal: (v) => new S("literal", { values: Array.isArray(v) ? v : [v] }),
    array: (item) => new S("array", { item }),
    tuple: (items) => new S("tuple", { items }),
    record: (key, value) => new S("record", { key, value }),
    union: (options) => new S("union", { options }),
    object: (shape) => new S("object", { shape }),
    preprocess: (_fn, schema) => schema,
    toJSONSchema: (schema) => ({ $schema: "https://json-schema.org/draft/2020-12/schema", ...schema.json() }),
  };
})();
