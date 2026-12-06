// The typed value encoding of the public query endpoints (`POST /api/v1/gql`, `/gremlin`,
// `/query` of the dev server, the WebAssembly engine's `runSavedQuery`; graphersal's
// `script::ValueEncoding::Typed`): JSON-native values stay native, a tag `{"@type", "@value"}`
// stands where JSON loses information (g:Int64, g:Double, g:UUID, the temporal tags,
// graphersal:Vector, g:Vertex, g:Edge, g:Path with its labels, g:Map, graphersal:Object,
// graphersal:Graph, graphersal:BlobRef).
//
// `untypedValue` turns such a value into the plain value JSON the views and the profile API have
// always shown (what `/execute` answers): a vertex `{id, label, labels?, properties}` (`labels`
// only beside a second label), an edge `{id, label, inVLabel, outVLabel, inV, outV, properties}`,
// a path the list of its objects, a uuid or temporal value its text, a g:Int64 a number (rounded
// beyond 2^53, as before), a vector the list of its values, graphersal:Object and
// graphersal:Graph their payload; g:Double, g:Map (entries plain) and graphersal:BlobRef stay
// tagged, as in plain value JSON.

const TEXT_TAGS = new Set([
  'g:UUID', 'gx:LocalDate', 'gx:LocalDateTime', 'gx:OffsetDateTime', 'gx:ZonedDateTime',
  'gx:LocalTime', 'gx:OffsetTime', 'gx:Duration', 'gx:Period', 'graphersal:Interval',
]);

/** The values of a `graphersal:Vector` payload, dequantized (an i8 or bit vector's f32 values). */
function vectorValues(payload) {
  const element = payload && payload.element;
  if (element === 'f32' || element === 'f16') return Array.isArray(payload.data) ? payload.data.slice() : [];
  if (element === 'i8') {
    const scale = Number(payload.scale) || 0;
    // The f32 product, shortest text: as the engine dequantizes and lowers it.
    return (payload.codes || []).map((code) => shortF32(Math.fround(code * Math.fround(scale))));
  }
  if (element === 'bit') {
    const out = [];
    const bits = String(payload.bits || '');
    for (let i = 0; i < (payload.dimension || 0); i++) {
      const byte = parseInt(bits.slice((i >> 3) * 2, (i >> 3) * 2 + 2), 16) || 0;
      out.push((byte >> (7 - (i & 7))) & 1 ? 1.0 : -1.0);
    }
    return out;
  }
  return [];
}

/** The shortest decimal of an f32 value that reads back as it (the engine's `short_f64`). */
function shortF32(value) {
  for (let digits = 1; digits <= 9; digits++) {
    const short = Number(value.toPrecision(digits));
    if (Math.fround(short) === value) return short;
  }
  return value;
}

/** A value of the typed encoding as plain value JSON (module comment). */
export function untypedValue(value) {
  if (Array.isArray(value)) return value.map(untypedValue);
  if (value === null || typeof value !== 'object') return value;
  if (!Object.prototype.hasOwnProperty.call(value, '@type')) {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = untypedValue(item);
    return out;
  }
  const tag = value['@type'];
  const payload = value['@value'];
  if (TEXT_TAGS.has(tag)) return payload;
  switch (tag) {
    case 'g:Int64': return Number(payload);
    case 'g:Double':
    case 'graphersal:BlobRef':
      return value;
    case 'g:Map': return { '@type': 'g:Map', '@value': untypedValue(payload) };
    case 'graphersal:Object': {
      // The payload's own keys are literal (its `@type` is the user's), its values typed.
      const out = {};
      for (const [key, item] of Object.entries(payload || {})) out[key] = untypedValue(item);
      return out;
    }
    case 'graphersal:Graph': return untypedValue(payload);
    case 'g:Path': return untypedValue((payload && payload.objects) || []);
    case 'graphersal:Vector': return vectorValues(payload);
    case 'g:Vertex': {
      const out = { id: payload.id, label: payload.label };
      if (Array.isArray(payload.labels) && payload.labels.length > 1) out.labels = payload.labels.slice();
      out.properties = untypedValue(payload.properties || {});
      return out;
    }
    case 'g:Edge':
      return {
        id: payload.id,
        label: payload.label,
        inVLabel: payload.in_v_label,
        outVLabel: payload.out_v_label,
        inV: payload.in_v,
        outV: payload.out_v,
        properties: untypedValue(payload.properties || {}),
      };
    default: return value;
  }
}
