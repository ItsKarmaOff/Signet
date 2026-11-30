#!/usr/bin/env python3
"""Turns the vendored Chromium extension API schemas into one normalized `assets/api-schema.json`.

Inputs (schema/chromium/, copied from chrome/common/extensions/api and extensions/common/api of Chromium):
  *.json        JSON schemas (comments and trailing commas allowed)
  *.idl         old IDL (`namespace x { ... }`)
  *.webidl      new WebIDL (`interface X { ... }` plus `partial interface Browser { ... }`)
  chrome__*_features.json, extensions__*_features.json   feature files (api, manifest, permission)

Output: assets/api-schema.json, one namespace per line (readable diffs). The model keeps Chromium's schema vocabulary
(type, ref, optional, enum, properties, items, choices, parameters, ...) but is the same for all three input formats:

  namespaces[ns] = { availability: [alt], functions: {name: fn}, events: {name: ev}, properties: {name: prop},
                     types: {name: type}, nodoc?, deprecated? }
  fn  = { parameters: [param], returns_async?: {parameters: [param]}, returns?: type, availability?, nodoc?,
          deprecated?, promises?: false }
  ev  = { parameters: [param], filters?: [param], extraParameters?: [param], options?: {...}, availability? }
  alt = one way a feature is available (see feature_alternatives): contexts, mv, deps, ... Alternatives are ORed.

Only what a stable desktop Chrome gives to a normal `extension` is kept: ChromeOS-only, dev/trunk/canary, allowlisted,
policy, flagged and internal features are dropped, so those namespaces and members are simply absent (as in Chrome).
Descriptions are dropped (the binder does not need them).

Usage (from this crate's directory, Python 3.8+, standard library only):
  python3 tools/gen_api_schema.py            write assets/api-schema.json and assets/api-status.json (bundle of api-status/*.json)
  python3 tools/gen_api_schema.py --check    exit 1 when the committed file is stale (CI and cargo test use this)
  python3 tools/gen_api_schema.py --init-status   create missing assets/api-status/<ns>.json (never overwrites)
  python3 tools/gen_api_schema.py --lint-status   check status files against the schema
"""
import hashlib
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SRC = os.path.join(ROOT, 'schema', 'chromium')
OUT = os.path.join(ROOT, 'assets', 'api-schema.json')
BUNDLE = os.path.join(ROOT, 'assets', 'api-status.json')
STATUS_DIR = os.path.join(ROOT, 'assets', 'api-status')
DESKTOP = ('win', 'mac', 'linux')

# ---------------------------------------------------------------------------------------------------------------
# Comment stripping and JSON loading
# ---------------------------------------------------------------------------------------------------------------


def strip_comments(text):
    return re.sub(r'("(?:[^"\\]|\\.)*")|//[^\n]*|/\*.*?\*/', lambda m: m.group(1) or '', text, flags=re.S)


def load_json(path):
    text = strip_comments(open(path, encoding='utf-8').read())
    text = re.sub(r',(\s*[}\]])', r'\1', text)
    return json.loads(text)


# ---------------------------------------------------------------------------------------------------------------
# Normalized types
# ---------------------------------------------------------------------------------------------------------------

SIMPLE = {'string': 'string', 'integer': 'integer', 'number': 'number', 'boolean': 'boolean', 'object': 'object',
          'array': 'array', 'function': 'function', 'any': 'any', 'binary': 'binary', 'null': 'null'}


def desktop_platforms(platforms):
    """None when available everywhere on desktop, a list when restricted to some desktop OSes, False when never."""
    if platforms is None:
        return None
    got = [p for p in DESKTOP if p in platforms]
    if not got:
        return False
    return None if len(got) == len(DESKTOP) else got


class Ctx:
    """Resolves `$ref` names of one namespace."""

    def __init__(self, ns, type_names, callbacks=None, typedefs=None):
        self.ns = ns
        self.type_names = type_names
        self.callbacks = callbacks or {}
        self.typedefs = typedefs or {}

    def ref(self, name):
        if name in self.typedefs:
            return self.typedefs[name]
        if '.' in name:
            return name
        if name in self.type_names:
            return self.ns + '.' + name
        return name


def json_type(t, cx, drop_name=False):
    """Normalizes one JSON schema type node."""
    out = {}
    if '$ref' in t:
        out['type'] = 'ref'
        out['ref'] = cx.ref(t['$ref'])
    else:
        out['type'] = SIMPLE.get(t.get('type'), t.get('type', 'any'))
    if t.get('name') is not None and not drop_name:
        out['name'] = t['name']
    for k in ('optional', 'nodoc', 'minimum', 'maximum', 'minLength', 'maxLength', 'minItems', 'maxItems', 'preserveNull',
              'isInstanceOf', 'does_not_support_promises', 'unsupported', 'nullable', 'value'):
        if k in t and t[k] not in (False,):
            out[k] = t[k]
    if t.get('deprecated'):
        out['deprecated'] = True
    if 'enum' in t:
        out['enum'] = [e if isinstance(e, str) else e['name'] for e in t['enum']]
    if 'choices' in t:
        out['choices'] = [json_type(c, cx) for c in t['choices']]
    if 'items' in t:
        out['items'] = json_type(t['items'], cx)
    if 'properties' in t:
        props = {}
        for k, v in t['properties'].items():
            if not isinstance(v, dict):
                continue
            if desktop_platforms(v.get('platforms')) is False:
                continue
            props[k] = json_type(v, cx, drop_name=True)
        out['properties'] = props
    ap = t.get('additionalProperties')
    if ap is not None:
        out['additionalProperties'] = True if ap is True else json_type(ap, cx)
    if 'parameters' in t:
        out['parameters'] = [json_type(p, cx) for p in t['parameters']]
    if 'functions' in t:
        out['functions'] = json_functions(t['functions'], cx)
    if 'events' in t:
        out['events'] = json_events(t['events'], cx)
    return out


def split_async(params, returns_async):
    """Moves a trailing `callback` parameter into returns_async (old schema style)."""
    if returns_async is not None:
        return params, returns_async
    if params and params[-1].get('type') == 'function' and params[-1].get('name') in ('callback', 'responseCallback'):
        last = params[-1]
        return params[:-1], {'parameters': last.get('parameters', []), **({'optional': True} if last.get('optional') else {})}
    return params, None


def json_function(f, cx):
    params = [json_type(p, cx) for p in f.get('parameters', [])]
    ra = None
    if f.get('returns_async'):
        r = f['returns_async']
        ra = {'parameters': [json_type(p, cx) for p in r.get('parameters', [])]}
        if r.get('optional'):
            ra['optional'] = True
    params, ra = split_async(params, ra)
    out = {'parameters': params}
    if ra is not None:
        out['returns_async'] = ra
    if f.get('returns'):
        out['returns'] = json_type(f['returns'], cx, drop_name=True)
    for k in ('nodoc', 'deprecated', 'unprivileged', 'allowAmbiguousOptionalArguments'):
        if f.get(k):
            out[k] = True
    if f.get('does_not_support_promises'):
        out['promises'] = False
    return out


def add_function(table, name, fn):
    if name in table:  # same name twice: Chromium overloads
        prev = table[name]
        table[name] = {'overloads': prev['overloads'] + [fn]} if 'overloads' in prev else {'overloads': [prev, fn]}
    else:
        table[name] = fn


def json_functions(lst, cx):
    out = {}
    for f in lst:
        if desktop_platforms(f.get('platforms')) is False:
            continue
        add_function(out, f['name'], json_function(f, cx))
    return out


def json_event(e, cx):
    out = {'parameters': [json_type(p, cx) for p in e.get('parameters', [])]}
    if e.get('filters'):
        out['filters'] = [json_type(p, cx) for p in e['filters']]
    if e.get('extraParameters'):
        out['extraParameters'] = [json_type(p, cx) for p in e['extraParameters']]
    opts = dict(e.get('options') or {})
    for k in ('supportsListeners', 'supportsRules', 'supportsFilters', 'maxListeners', 'conditions', 'actions'):
        if k in e:
            opts[k] = e[k]
    if opts:
        out['options'] = {k: v for k, v in opts.items() if k in ('supportsListeners', 'supportsRules', 'supportsFilters', 'maxListeners', 'conditions', 'actions')}
    for k in ('nodoc', 'deprecated'):
        if e.get(k):
            out[k] = True
    return out


def json_events(lst, cx):
    out = {}
    for e in lst:
        if desktop_platforms(e.get('platforms')) is False:
            continue
        out[e['name']] = json_event(e, cx)
    return out


def json_namespace(n):
    type_names = {t['id'] for t in n.get('types', []) if 'id' in t}
    cx = Ctx(n['namespace'], type_names)
    ns = {'functions': json_functions(n.get('functions', []), cx), 'events': json_events(n.get('events', []), cx),
          'properties': {}, 'types': {}}
    for k, v in (n.get('properties') or {}).items():
        if isinstance(v, dict) and desktop_platforms(v.get('platforms')) is not False:
            ns['properties'][k] = json_type(v, cx, drop_name=True)
    for t in n.get('types', []):
        if desktop_platforms(t.get('platforms')) is False:
            continue
        nt = json_type(t, cx, drop_name=True)
        ns['types'][t['id']] = nt
    for k in ('nodoc', 'deprecated'):
        if n.get(k):
            ns[k] = True
    ns['_platforms'] = n.get('platforms')
    # `tabs.onUpdated` takes a `tabs.UpdateFilter` (Chromium declares it in code, not in the schema).
    on_updated = ns['events'].get('onUpdated') if n['namespace'] == 'tabs' else None
    if on_updated is not None and 'filters' not in on_updated:
        on_updated['filters'] = [
            {'name': 'urls', 'type': 'array', 'items': {'type': 'string'}},
            {'name': 'properties', 'type': 'array', 'items': {'type': 'string'}},
            {'name': 'tabId', 'type': 'integer'},
            {'name': 'windowId', 'type': 'integer'},
        ]
    return ns


# ---------------------------------------------------------------------------------------------------------------
# IDL (old and WebIDL) parser
# ---------------------------------------------------------------------------------------------------------------

TOKEN = re.compile(r'\s*(?:(?P<str>"(?:[^"\\]|\\.)*")|(?P<num>-?\d+(?:\.\d+)?)|(?P<id>[A-Za-z_][\w.]*)|(?P<sym>\.\.\.|[{}()\[\]<>;:,=?]))')


def tokenize(text):
    text = strip_comments(text)
    pos, out = 0, []
    while True:
        m = TOKEN.match(text, pos)
        if not m:
            if text[pos:].strip():
                raise SyntaxError('bad token near: ' + text[pos:pos + 40].strip())
            return out
        pos = m.end()
        if m.group('str') is not None:
            out.append(('str', json.loads(m.group('str'))))
        elif m.group('num') is not None:
            out.append(('num', m.group('num')))
        elif m.group('id') is not None:
            out.append(('id', m.group('id')))
        else:
            out.append(('sym', m.group('sym')))


class IdlParser:
    def __init__(self, text, fname):
        self.t = tokenize(text)
        self.i = 0
        self.fname = fname

    def peek(self, k=0):
        return self.t[self.i + k] if self.i + k < len(self.t) else ('eof', '')

    def take(self):
        tok = self.t[self.i]
        self.i += 1
        return tok

    def is_sym(self, s, k=0):
        return self.peek(k) == ('sym', s)

    def eat_sym(self, s):
        if self.is_sym(s):
            self.i += 1
            return True
        return False

    def expect(self, s):
        if not self.eat_sym(s):
            raise SyntaxError('%s: expected %r got %r near token %d' % (self.fname, s, self.peek(), self.i))

    def ident(self):
        k, v = self.take()
        if k != 'id':
            raise SyntaxError('%s: expected identifier got %r' % (self.fname, (k, v)))
        return v

    def attrs(self):
        out = {}
        if not self.eat_sym('['):
            return out
        while not self.eat_sym(']'):
            if self.eat_sym(','):
                continue
            key = self.ident()
            val = True
            if self.eat_sym('='):
                if self.eat_sym('('):
                    val = []
                    while not self.eat_sym(')'):
                        if not self.eat_sym(','):
                            val.append(self.take()[1])
                else:
                    val = self.take()[1]
            out[key] = val
        return out

    def type(self):
        """Parses a WebIDL or old IDL type into an intermediate form {k, ...}."""
        if self.eat_sym('('):  # union
            members = [self.type()]
            while self.peek() == ('id', 'or'):
                self.i += 1
                members.append(self.type())
            self.expect(')')
            t = {'k': 'union', 'of': members}
        else:
            name = self.ident()
            while self.peek()[0] == 'id' and name in ('unsigned', 'unrestricted', 'long') and self.peek()[1] in ('long', 'short', 'double', 'float'):
                name += ' ' + self.ident()
            if name in ('sequence', 'Promise', 'record') and self.is_sym('<'):
                self.expect('<')
                inner = [self.type()]
                while self.eat_sym(','):
                    inner.append(self.type())
                self.expect('>')
                t = {'k': name, 'of': inner}
            else:
                t = {'k': 'name', 'name': name}
        while True:
            if self.eat_sym('?'):
                t = dict(t, nullable=True)
            elif self.is_sym('[') and self.is_sym(']', 1):
                self.i += 2
                t = {'k': 'sequence', 'of': [t]}
            else:
                return t

    def args(self):
        self.expect('(')
        out = []
        while not self.eat_sym(')'):
            if self.eat_sym(','):
                continue
            attrs = self.attrs()
            optional = False
            if self.peek() == ('id', 'optional'):
                self.i += 1
                optional = True
            ty = self.type()
            self.eat_sym('...')
            name = self.ident()
            if self.eat_sym('='):
                self.take()
                optional = True
            out.append({'name': name, 'type': ty, 'optional': optional, 'attrs': attrs})
        return out

    def members(self):
        """Members of an interface or dictionary body."""
        out = []
        self.expect('{')
        while not self.eat_sym('}'):
            attrs = self.attrs()
            m = {'attrs': attrs, 'static': False, 'required': False, 'optional': False}
            while self.peek()[0] == 'id' and self.peek()[1] in ('static', 'required', 'optional', 'readonly', 'attribute', 'const'):
                w = self.ident()
                m[w] = True
            ty = self.type()
            name = self.ident()
            m['type'], m['name'] = ty, name
            if self.is_sym('('):
                m['args'] = self.args()
            if self.eat_sym('='):
                m['default'] = self.take()[1]
            self.expect(';')
            out.append(m)
        return out

    def definitions(self, into):
        while self.i < len(self.t):
            if self.eat_sym('}'):
                return
            attrs = self.attrs()
            kw = self.ident()
            if kw == 'namespace':
                name = self.ident()
                self.expect('{')
                sub = {'name': name, 'attrs': attrs, 'defs': []}
                self.definitions(sub['defs'])
                self.eat_sym(';')
                into.append(('namespace', sub))
            elif kw == 'partial':
                self.ident()
                name = self.ident()
                into.append(('partial', {'name': name, 'members': self.members()}))
                self.expect(';')
            elif kw == 'interface':
                name = self.ident()
                parent = None
                if self.eat_sym(':'):
                    parent = self.ident()
                into.append(('interface', {'name': name, 'parent': parent, 'attrs': attrs, 'members': self.members()}))
                self.expect(';')
            elif kw == 'dictionary':
                name = self.ident()
                parent = self.ident() if self.eat_sym(':') else None
                into.append(('dictionary', {'name': name, 'parent': parent, 'attrs': attrs, 'members': self.members()}))
                self.expect(';')
            elif kw == 'enum':
                name = self.ident()
                self.expect('{')
                vals = []
                while not self.eat_sym('}'):
                    if self.eat_sym(','):
                        continue
                    a = self.attrs()
                    k, v = self.take()
                    vals.append({'value': v, 'attrs': a})
                self.expect(';')
                into.append(('enum', {'name': name, 'attrs': attrs, 'values': vals}))
            elif kw == 'callback':
                name = self.ident()
                self.expect('=')
                ret = self.type()
                into.append(('callback', {'name': name, 'ret': ret, 'args': self.args(), 'attrs': attrs}))
                self.expect(';')
            elif kw == 'typedef':
                ty = self.type()
                name = self.ident()
                into.append(('typedef', {'name': name, 'type': ty, 'attrs': attrs}))
                self.expect(';')
            else:
                raise SyntaxError('%s: unknown definition %r' % (self.fname, kw))


PRIMS = {'DOMString': 'string', 'ByteString': 'string', 'USVString': 'string', 'long': 'integer', 'short': 'integer',
         'unsigned long': 'integer', 'unsigned short': 'integer', 'long long': 'integer', 'unsigned long long': 'integer',
         'double': 'number', 'float': 'number', 'unrestricted double': 'number', 'boolean': 'boolean', 'object': 'object',
         'any': 'any', 'ArrayBuffer': 'binary', 'BufferSource': 'binary', 'Function': 'function',
         'undefined': 'null', 'void': 'null', 'DOMTimeStamp': 'number', 'DOMHighResTimeStamp': 'number'}


def idl_type(t, cx, extra=None):
    """Intermediate IDL type -> normalized type. `extra` merges keys (name, optional...)."""
    k = t['k']
    if k == 'sequence':
        out = {'type': 'array', 'items': idl_type(t['of'][0], cx)}
    elif k == 'Promise':
        out = idl_type(t['of'][0], cx)
    elif k == 'record':
        out = {'type': 'object', 'additionalProperties': idl_type(t['of'][1], cx)}
    elif k == 'union':
        out = {'type': 'any', 'choices': [idl_type(m, cx) for m in t['of']]}
    else:
        n = t['name']
        if n in PRIMS:
            out = {'type': PRIMS[n]}
        elif n in cx.callbacks:
            out = {'type': 'function', 'parameters': [idl_param(a, cx) for a in cx.callbacks[n]['args']]}
        else:
            r = cx.ref(n)
            out = {'type': 'ref', 'ref': r}
    if t.get('nullable'):
        out['nullable'] = True
    if extra:
        out.update(extra)
    return out


def idl_param(a, cx):
    extra = {'name': a['name']}
    if a['optional']:
        extra['optional'] = True
    if a['attrs'].get('instanceOf'):
        extra['isInstanceOf'] = a['attrs']['instanceOf']
    out = idl_type(a['type'], cx, extra)
    return {'name': out.pop('name'), **out}


def idl_function(m, cx):
    args = list(m['args'])
    ret = m['type']
    params, ra = [], None
    for idx, a in enumerate(args):
        t = a['type']
        is_last = idx == len(args) - 1
        if is_last and t['k'] == 'name' and t['name'] in cx.callbacks and a['name'] in ('callback', 'responseCallback', 'cb'):
            cb = cx.callbacks[t['name']]
            ra = {'parameters': [idl_param(p, cx) for p in cb['args']]}
            if a['optional']:
                ra['optional'] = True
            continue
        params.append(idl_param(a, cx))
    fn = {'parameters': params}
    if ret['k'] == 'Promise':
        inner = ret['of'][0]
        ra = {'parameters': []}
        if not (inner['k'] == 'name' and inner['name'] in ('undefined', 'void')):
            p = idl_type(inner, cx, {'name': 'result'})
            if inner.get('nullable'):
                p['optional'] = True
            ra['parameters'] = [p]
    elif not (ret['k'] == 'name' and ret['name'] in ('void', 'undefined')):
        fn['returns'] = idl_type(ret, cx)
    if ra is not None:
        fn['returns_async'] = ra
    flags(m['attrs'], fn)
    return fn


def flags(attrs, out):
    if attrs.get('nodoc'):
        out['nodoc'] = True
    if attrs.get('deprecated'):
        out['deprecated'] = True


def idl_dictionary(d, cx, old_idl):
    props = {}
    for m in d['members']:
        if desktop_platforms(m['attrs'].get('platforms')) is False:
            continue
        optional = m['optional'] if old_idl else not m['required']
        extra = {}
        if optional:
            extra['optional'] = True
        if m['attrs'].get('instanceOf'):
            extra['isInstanceOf'] = m['attrs']['instanceOf']
        p = idl_type(m['type'], cx, extra)
        flags(m['attrs'], p)
        props[m['name']] = p
    out = {'type': 'object', 'properties': props}
    flags(d['attrs'], out)
    return out


def idl_enum(e):
    out = {'type': 'string', 'enum': [v['value'] for v in e['values']]}
    flags(e['attrs'], out)
    return out


def convert_idl(path):
    """Returns {namespace: normalized namespace} for one .idl/.webidl file."""
    fname = os.path.basename(path)
    p = IdlParser(open(path, encoding='utf-8').read(), fname)
    defs = []
    p.definitions(defs)
    old = path.endswith('.idl')
    result = {}
    if old:
        for kind, ns in defs:
            if kind != 'namespace':
                continue
            result[ns['name']] = convert_old_namespace(ns)
        return result
    # WebIDL: find the interface chain Browser -> ... -> Interface, name namespaces after the attribute names.
    interfaces = {d['name']: d for k, d in defs if k == 'interface'}
    chain = {}  # interface name -> (parent interface, attribute name)
    for k, d in defs:
        if k == 'partial':
            for m in d['members']:
                if m.get('attribute') and m['type']['k'] == 'name':
                    chain[m['type']['name']] = (d['name'], m['name'])

    def nsname(iface):
        parts, cur = [], iface
        while cur in chain:
            cur, nm = chain[cur]
            parts.insert(0, nm)
        return '.'.join(parts) if cur == 'Browser' else None

    callbacks = {d['name']: d for k, d in defs if k == 'callback'}
    typedefs = {}
    for k, d in defs:
        if k == 'typedef' and d['attrs'].get('ExternalExtensionType'):
            typedefs[d['name']] = d['attrs']['ExternalExtensionType']
    dicts = [d for k, d in defs if k == 'dictionary']
    enums = [d for k, d in defs if k == 'enum']
    nss = [(nsname(n), n) for n in interfaces if nsname(n) and not n.endswith('Event') and (interfaces[n]['parent'] != 'ExtensionEvent')]
    # Interfaces that are just containers (Enterprise, System) have only attribute members: skip them as namespaces.
    nss = [(nm, n) for nm, n in nss if any(not m.get('attribute') or m['type']['k'] != 'name' or m['type']['name'] not in chain for m in interfaces[n]['members']) or not any(m.get('attribute') for m in interfaces[n]['members'])]
    if not nss:
        return {}
    type_names = {d['name'] for d in dicts} | {e['name'] for e in enums}
    main = nss[0][0]
    cx = Ctx(main, type_names, callbacks, typedefs)
    types = {}
    for d in dicts:
        types[d['name']] = idl_dictionary(d, cx, False)
    for e in enums:
        types[e['name']] = idl_enum(e)
    for nm, n in nss:
        iface = interfaces[n]
        ns = {'functions': {}, 'events': {}, 'properties': {}, 'types': types if nm == main else {}}
        for m in iface['members']:
            if desktop_platforms(m['attrs'].get('platforms')) is False:
                continue
            if m.get('const'):
                prop = idl_type(m['type'], cx)
                prop['value'] = int(m['default']) if m['type']['k'] == 'name' and PRIMS.get(m['type']['name']) in ('integer', 'number') and re.fullmatch(r'-?\d+', str(m.get('default', ''))) and 'StringValue' not in m['attrs'] else m['attrs'].get('StringValue', m.get('default'))
                if 'StringValue' in m['attrs']:
                    prop['type'] = 'string'
                ns['properties'][m['name']] = prop
            elif m.get('attribute'):
                t = m['type']
                if t['k'] == 'name' and t['name'] in interfaces and interfaces[t['name']]['parent'] == 'ExtensionEvent':
                    ev = interfaces[t['name']]
                    add = [x for x in ev['members'] if x['name'] == 'addListener']
                    lcb = add[0]['args'][0]['type']['name'] if add else None
                    cbd = callbacks.get(lcb)
                    e = {'parameters': [idl_param(a, cx) for a in (cbd['args'] if cbd else [])]}
                    if m['attrs'].get('maxListeners'):
                        e['options'] = {'maxListeners': int(m['attrs']['maxListeners'])}
                    flags(m['attrs'], e)
                    ns['events'][m['name']] = e
                elif t['k'] == 'name' and t['name'] in chain:
                    pass
                else:
                    pr = idl_type(t, cx)
                    flags(m['attrs'], pr)
                    ns['properties'][m['name']] = pr
            elif m.get('args') is not None:
                add_function(ns['functions'], m['name'], idl_function(m, cx))
        flags(iface['attrs'], ns)
        ns['_platforms'] = list(iface['attrs']['platforms']) if isinstance(iface['attrs'].get('platforms'), list) else None
        result[nm] = ns
    return result


def convert_old_namespace(n):
    defs = n['defs']
    callbacks = {d['name']: d for k, d in defs if k == 'callback'}
    dicts = [d for k, d in defs if k == 'dictionary']
    enums = [d for k, d in defs if k == 'enum']
    interfaces = {d['name']: d for k, d in defs if k == 'interface'}
    cx = Ctx(n['name'], {d['name'] for d in dicts} | {e['name'] for e in enums}, callbacks)
    ns = {'functions': {}, 'events': {}, 'properties': {}, 'types': {}}
    for d in dicts:
        ns['types'][d['name']] = idl_dictionary(d, cx, True)
    for e in enums:
        ns['types'][e['name']] = idl_enum(e)
    for m in interfaces.get('Functions', {'members': []})['members']:
        if desktop_platforms(m['attrs'].get('platforms')) is not False:
            add_function(ns['functions'], m['name'], idl_function(m, cx))
    for m in interfaces.get('Events', {'members': []})['members']:
        ev = {'parameters': [idl_param(a, cx) for a in m.get('args', [])]}
        flags(m['attrs'], ev)
        ns['events'][m['name']] = ev
    for m in interfaces.get('Properties', {'members': []})['members']:
        ns['properties'][m['name']] = idl_type(m['type'], cx)
    flags(n['attrs'], ns)
    ns['_platforms'] = list(n['attrs']['platforms']) if isinstance(n['attrs'].get('platforms'), list) else None
    return ns


# ---------------------------------------------------------------------------------------------------------------
# Features: availability
# ---------------------------------------------------------------------------------------------------------------


def load_features(kind):
    feats = {}
    for prefix in ('chrome', 'extensions'):
        for k, v in load_json(os.path.join(SRC, '%s__%s_features.json' % (prefix, kind))).items():
            feats.setdefault(k, []).extend(v if isinstance(v, list) else [v])
    return feats


class Features:
    """Evaluates features for 'a stable desktop Chrome, extension type `extension`'."""

    def __init__(self):
        self.api = load_features('api')
        self.manifest = load_features('manifest')
        self.permission = load_features('permission')
        self._memo = {}

    @staticmethod
    def basic_ok(d, stable_only=True):
        """Static filters shared by api, manifest and permission features."""
        if not isinstance(d, dict):
            return False
        et = d.get('extension_types')
        if et is not None and et != 'all' and 'extension' not in et:
            return False
        if d.get('allowlist') or d.get('feature_flag') or d.get('internal') or d.get('command_line_switch'):
            return False
        if d.get('location') in ('component', 'policy', 'external_component'):
            return False
        if d.get('session_types'):
            return False
        if desktop_platforms(d.get('platforms')) is False:
            return False
        if stable_only and d.get('channel', 'stable') != 'stable':
            return False
        return True

    def dep_ok(self, dep):
        kind, _, name = dep.partition(':')
        if kind == 'permission':
            return any(self.basic_ok(d) and self.deps_ok(d) for d in self.permission.get(name, []))
        if kind == 'manifest':
            return any(self.basic_ok(d) and self.deps_ok(d) for d in self.manifest.get(name, []))
        if kind == 'api':
            return bool(self.api_alternatives(name))
        return False  # behavior:* and anything unknown

    def deps_ok(self, d):
        return all(self.dep_ok(x) for x in d.get('dependencies', []))

    def api_alternatives(self, name):
        """Normalized availability alternatives of an api feature (namespace or member), [] when unavailable."""
        if name in self._memo:
            return self._memo[name]
        self._memo[name] = []  # cycle guard
        out = []
        for d in self.api.get(name, []):
            if not self.basic_ok(d, stable_only=False):
                continue
            if d.get('channel', 'stable') != 'stable':
                continue
            if not self.deps_ok(d):
                continue
            ctxs = d.get('contexts')
            if ctxs is not None:
                ctxs = [ctxs] if isinstance(ctxs, str) else ctxs
                keep = [c for c in ctxs if c in ('privileged_extension', 'unprivileged_extension', 'offscreen_extension', 'content_script', 'user_script', 'web_page', 'privileged_web_page', 'all')]
                if not keep:
                    continue
                ctxs = keep
            alt = {}
            if ctxs is not None:
                alt['contexts'] = ctxs
            lo, hi = d.get('min_manifest_version'), d.get('max_manifest_version')
            if lo or hi:
                alt['mv'] = [lo or 2, hi or 3]
            if d.get('dependencies'):
                alt['deps'] = list(d['dependencies'])
            pf = desktop_platforms(d.get('platforms'))
            if pf:
                alt['platforms'] = pf
            if d.get('location') == 'unpacked':
                alt['unpacked'] = True
            if d.get('requires_delegated_availability_check'):
                alt['delegated'] = True
            if d.get('disallow_for_service_workers'):
                alt['noServiceWorker'] = True
            if d.get('matches'):
                alt['matches'] = d['matches']
            if d.get('developer_mode_only'):
                alt['developerMode'] = True
            # `"dependencies": []` makes a member feature stand alone: the namespace's own requirements do not apply to it
            # (`management.getSelf` needs no `management` permission).
            if d.get('noparent') or (name != name.split('.')[0] and not ctxs and d.get('dependencies') == []):
                alt['noParent'] = True
            out.append(alt)
        self._memo[name] = out
        return out

    def has_entry(self, name):
        return name in self.api

    def permission_info(self):
        out = {}
        for name, ds in sorted(self.permission.items()):
            good = [d for d in ds if self.basic_ok(d) and self.deps_ok(d)]
            if not good:
                continue
            alts = []
            for d in good:
                a = {}
                lo, hi = d.get('min_manifest_version'), d.get('max_manifest_version')
                if lo or hi:
                    a['mv'] = [lo or 2, hi or 3]
                pf = desktop_platforms(d.get('platforms'))
                if pf:
                    a['platforms'] = pf
                if d.get('location') == 'unpacked':
                    a['unpacked'] = True
                if d.get('dependencies'):
                    a['deps'] = list(d['dependencies'])
                alts.append(a)
            out[name] = alts if any(alts) else True
        return out

    def manifest_info(self):
        out = {}
        for name, ds in sorted(self.manifest.items()):
            good = [d for d in ds if self.basic_ok(d) and self.deps_ok(d)]
            if not good:
                continue
            alts = []
            for d in good:
                a = {}
                lo, hi = d.get('min_manifest_version'), d.get('max_manifest_version')
                if lo or hi:
                    a['mv'] = [lo or 2, hi or 3]
                pf = desktop_platforms(d.get('platforms'))
                if pf:
                    a['platforms'] = pf
                if d.get('location') == 'unpacked':
                    a['unpacked'] = True
                alts.append(a)
            out[name] = alts if any(alts) else True
        return out


# ---------------------------------------------------------------------------------------------------------------
# Assembly
# ---------------------------------------------------------------------------------------------------------------


def collect():
    parsed = {}
    for fname in sorted(os.listdir(SRC)):
        path = os.path.join(SRC, fname)
        if '__' in fname:
            continue
        if fname.endswith('.json'):
            data = load_json(path)
            for n in data:
                parsed[n['namespace']] = json_namespace(n)
        elif fname.endswith(('.idl', '.webidl')):
            parsed.update(convert_idl(path))
    return parsed


def build():
    feats = Features()
    parsed = collect()
    namespaces = {}
    for name in sorted(parsed):
        ns = parsed[name]
        plat = ns.pop('_platforms', None)
        if desktop_platforms(plat) is False:
            continue
        alts = feats.api_alternatives(name)
        if name in INTERNAL_TYPE_NAMESPACES:
            ns['internal'] = True  # only types: referenced by other APIs, never exposed as chrome.<name>
        elif not alts:
            continue  # unavailable on stable desktop: absent, like Chrome
        ns['availability'] = alts
        # Member level availability (own entries only; the parent is always required as well).
        for table in ('functions', 'events', 'properties'):
            for mname in list(ns[table]):
                key = name + '.' + mname
                if feats.has_entry(key):
                    malts = feats.api_alternatives(key)
                    if not malts:
                        del ns[table][mname]
                        continue
                    target = ns[table][mname]
                    for sig in (target['overloads'] if 'overloads' in target else [target]):
                        sig['availability'] = malts
        namespaces[name] = {k: v for k, v in ns.items() if v not in ({}, [])}
        for k in ('functions', 'events', 'properties', 'types'):
            namespaces[name].setdefault(k, {})
    # Event "Event" objects and StorageArea-like types keep their own functions/events inside types.
    inputs = hashlib.sha256()
    for fname in sorted(os.listdir(SRC)):
        inputs.update(fname.encode())
        inputs.update(open(os.path.join(SRC, fname), 'rb').read())
    return {
        '$meta': {
            'generator': 'tools/gen_api_schema.py',
            'source': 'Chromium main, chrome/common/extensions/api and extensions/common/api (vendored in schema/chromium)',
            'inputsSha256': inputs.hexdigest(),
            'target': 'stable desktop Chrome, extension type "extension" (win, mac, linux)',
        },
        'namespaces': namespaces,
        'permissions': feats.permission_info(),
        'manifestKeys': feats.manifest_info(),
    }


def dump(doc):
    """One namespace per line: diffs stay readable without pretty printing everything."""
    def j(v):
        return json.dumps(v, separators=(',', ':'), ensure_ascii=False, sort_keys=True)
    lines = ['{', '"$meta":' + j(doc['$meta']) + ',', '"namespaces":{']
    names = sorted(doc['namespaces'])
    for i, n in enumerate(names):
        lines.append(j(n) + ':' + j(doc['namespaces'][n]) + (',' if i + 1 < len(names) else ''))
    lines.append('},')
    lines.append('"permissions":' + j(doc['permissions']) + ',')
    lines.append('"manifestKeys":' + j(doc['manifestKeys']))
    lines.append('}')
    return '\n'.join(lines) + '\n'


# ---------------------------------------------------------------------------------------------------------------
# Status files
# ---------------------------------------------------------------------------------------------------------------


def init_status(doc):
    """Creates missing per-namespace status files. Initial values come from the audit (`INITIAL`)."""
    os.makedirs(STATUS_DIR, exist_ok=True)
    made = 0
    for ns in sorted(doc['namespaces']):
        path = os.path.join(STATUS_DIR, ns + '.json')
        if os.path.exists(path):
            continue
        status = INITIAL.get(ns, 'stub')
        body = {'status': status, 'notes': INITIAL_NOTES.get(ns, ''), 'members': INITIAL_MEMBERS.get(ns, {})}
        with open(path, 'w', encoding='utf-8') as f:
            json.dump(body, f, indent=2)
            f.write('\n')
        made += 1
    print('created %d status file(s)' % made)


def lint_status(doc):
    bad = 0
    for fname in sorted(os.listdir(STATUS_DIR)) if os.path.isdir(STATUS_DIR) else []:
        if not fname.endswith('.json'):
            continue
        ns = fname[:-5]
        body = json.load(open(os.path.join(STATUS_DIR, fname), encoding='utf-8'))
        if ns not in doc['namespaces']:
            print('%s: namespace is not in the schema (absent on desktop Chrome)' % fname)
            bad += 1
            continue
        if body.get('status') not in ('implemented', 'partial', 'stub', 'absent'):
            print('%s: status must be implemented, partial, stub or absent' % fname)
            bad += 1
        spec = doc['namespaces'][ns]
        for m, v in (body.get('members') or {}).items():
            if v.get('status') not in ('implemented', 'partial', 'stub'):
                print('%s: member %s has a bad status' % (fname, m))
                bad += 1
            if not any(m in spec.get(t, {}) for t in ('functions', 'events', 'properties')) and '.' not in m:
                print('%s: member %s is not in the schema' % (fname, m))
                bad += 1
    for ns in doc['namespaces']:
        if not os.path.exists(os.path.join(STATUS_DIR, ns + '.json')):
            print('%s.json: missing (run --init-status)' % ns)
            bad += 1
    return bad


INTERNAL_TYPE_NAMESPACES = ('events', 'types', 'extensionTypes')

# Statuses from the audit (section 3), used once by --init-status. Anything not listed is a stub.
INITIAL = {
    'alarms': 'implemented', 'commands': 'implemented', 'contextMenus': 'implemented', 'offscreen': 'implemented',
    'permissions': 'implemented', 'runtime': 'partial', 'tabs': 'partial', 'windows': 'partial', 'action': 'partial',
    'browserAction': 'partial', 'storage': 'partial', 'i18n': 'partial', 'extension': 'partial', 'management': 'partial',
    'notifications': 'partial', 'declarativeNetRequest': 'partial', 'proxy': 'partial', 'privacy': 'partial',
    'webRequest': 'partial', 'webNavigation': 'partial',
}
INITIAL_NOTES = {
    'runtime': 'Messaging to other extensions, native messaging, getBackgroundPage and most lifecycle events are missing.',
    'tabs': 'Many members are registered but fail in the app; see the audit.',
    'windows': 'One synthetic window.',
    'notifications': 'Only title and body reach the OS; click events are never reported.',
    'declarativeNetRequest': 'modifyHeaders and allowAllRequests are only partly wired.',
    'privacy': 'Only network.webRTCIPHandlingPolicy reaches the engine.',
    'webRequest': 'Only onAuthRequired (proxy 407).',
    'webNavigation': 'Main frame only.',
}


def _stub(*names, why=''):
    return {n: {'status': 'stub', **({'notes': why} if why else {})} for n in names}


# Member overrides from the audit, also used once by --init-status.
INITIAL_MEMBERS = {
    'tabs': _stub('captureVisibleTab', 'detectLanguage', 'move', 'discard', 'group', 'ungroup', 'connect', 'setZoom', 'getZoom',
                  'setZoomSettings', 'getZoomSettings', 'onMoved', 'onHighlighted', 'onAttached', 'onDetached', 'onReplaced', 'onZoomChange',
                  why='Registered or absent in the host; see the audit.'),
    'windows': _stub('create', 'update', 'remove', 'onCreated', 'onRemoved', 'onFocusChanged', 'onBoundsChanged', why='One synthetic window.'),
    'runtime': _stub('setUninstallURL', 'requestUpdateCheck', 'connectNative', 'sendNativeMessage', 'getBackgroundPage', 'onMessageExternal',
                     'onConnectExternal', 'onUserScriptMessage', 'onUserScriptConnect'),
    'action': _stub('getUserSettings', 'openPopup', 'onUserSettingsChanged'),
    'notifications': _stub('onClicked', 'onButtonClicked', 'onClosed', 'onPermissionLevelChanged', why='The app never reports clicks.'),
}


def status_bundle():
    """All assets/api-status/<ns>.json in one generated file (one namespace per line), embedded into the page config."""
    out = {}
    if os.path.isdir(STATUS_DIR):
        for fname in sorted(os.listdir(STATUS_DIR)):
            if fname.endswith('.json'):
                body = json.load(open(os.path.join(STATUS_DIR, fname), encoding='utf-8'))
                out[fname[:-5]] = {'status': body['status'], 'members': {k: {'status': v['status']} for k, v in (body.get('members') or {}).items()}}
    lines = ['{']
    names = sorted(out)
    for i, n in enumerate(names):
        lines.append(json.dumps(n) + ':' + json.dumps(out[n], separators=(',', ':'), sort_keys=True) + (',' if i + 1 < len(names) else ''))
    lines.append('}')
    return '\n'.join(lines) + '\n'


def main(argv):
    doc = build()
    text = dump(doc)
    if '--init-status' in argv:
        init_status(doc)
        return 0
    if '--lint-status' in argv:
        return 1 if lint_status(doc) else 0
    if '--check' in argv:
        stale = []
        for path, want in ((OUT, text), (BUNDLE, status_bundle())):
            have = open(path, encoding='utf-8').read() if os.path.exists(path) else ''
            if have != want:
                stale.append(os.path.relpath(path, ROOT))
        if stale:
            sys.stderr.write('%s stale: run `python3 tools/gen_api_schema.py` in crates/signet-extensions\n' % ', '.join(stale))
            return 1
        print('api-schema.json and api-status.json are up to date (%d namespaces)' % len(doc['namespaces']))
        return 0
    with open(OUT, 'w', encoding='utf-8') as f:
        f.write(text)
    with open(BUNDLE, 'w', encoding='utf-8') as f:
        f.write(status_bundle())
    print('wrote %s (%d namespaces, %d bytes)' % (os.path.relpath(OUT, ROOT), len(doc['namespaces']), len(text)))
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
