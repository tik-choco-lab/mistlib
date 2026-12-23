"""Offline fixtures for each API inventory and the comparison policy."""

import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest

from api_diff import c_declarations, c_exports, compare, load_allowlist, rust_items, ts_items, wasm_surface


class ApiDiffTest(unittest.TestCase):
    def test_c_signatures_and_only_defined_function_exports(self):
        source = '''
        // #[no_mangle] pub extern "C" fn commented() {}
        #[no_mangle]
        #[allow(dead_code)]
        pub unsafe extern "C" fn read(
            dest: *mut u8, callback: Option<extern "C" fn(u32, usize) -> bool>,
        ) -> u32 { 0 }
        #[unsafe(no_mangle)]
        pub extern "C" fn available() {}
        pub extern "C" fn mangled() {}
        '''
        declarations = c_declarations(source)
        self.assertEqual(declarations, {
            "read": '(*mut u8,Option<extern"C"fn(u32,usize)->bool>)->u32',
            "available": "()->()",
        })
        self.assertEqual(c_declarations(source.replace("dest:", "dst:")), declarations)
        self.assertEqual(c_exports("read T 0 0\nother W 0 0\nobj D 0 0\n_ZNabc T 0 0\nrust_eh_personality T 0 0\n",
                                   declarations),
                         {"read": declarations["read"], "other": "signature unavailable"})
        self.assertEqual(c_exports("read T 0 0\n", declarations), {"read": declarations["read"]})

    def test_typescript_classes_generics_overloads_and_nested_parameters(self):
        source = '''
        /* export function old(): void; */
        export function run(cb: (a: Map<string, number>) => void, arg?: { x: number }): Promise<void>;
        export function run(text: string): void;
        export declare class Peer<T> {
            private hidden(x: number): void;
            constructor(id: string);
            static open(...ids: string[]): Peer<string>;
            send<U>(payload: U): boolean;
            callback: (value: T) => void;
        }
        export interface LowLevel { raw(a: number): void; }
        export default function __wbg_init(): void;
        '''
        found = ts_items(source)
        self.assertEqual(found, {
            "run": ["function ((a:Map<string,number>)=>void,?{x:number}):Promise<void>",
                    "function (string):void"],
            "Peer": ["class <T>"],
            "Peer.constructor": ["(string)"],
            "Peer::open": ["static(...string[]):Peer<string>"],
            "Peer.send": ["<U>(U):boolean"],
            "default": ["function ():void"],
        })
        self.assertEqual(ts_items(source.replace("payload:", "data:")), found)

    def test_rust_public_paths_include_reexports_and_methods(self):
        def item(name, kind, data, visibility="public"):
            return {"name": name, "visibility": visibility, "inner": {kind: data}}

        def fn(name):
            return item(name, "function", {
                "sig": {"inputs": [["name", {"resolved_path": {"path": "Thing", "id": 20, "args": None}}]],
                        "output": {"primitive": "bool"}, "is_c_variadic": False},
                "header": {"abi": "Rust"}, "generics": {}, "has_body": True,
            })

        document = {"root": 0, "paths": {"20": {"path": ["some_crate", "Thing"]}}, "index": {
            "0": item("example", "module", {"items": [1, 2, 3]}),
            "1": item("Record", "struct", {"kind": "unit", "generics": {}, "impls": [5]}),
            "2": item("hidden", "module", {"items": [4]}, "crate"),
            "3": item(None, "use", {"id": 4, "name": "alias", "is_glob": False}),
            "4": fn("original"),
            "5": item(None, "impl", {"trait": None, "items": [6]}),
            "6": fn("method"),
        }}
        found = rust_items(document)
        self.assertEqual(set(found), {"example", "example::alias", "example::Record", "example::Record::method"})
        self.assertIn("some_crate::Thing", found["example::alias"][0])
        document["index"]["4"]["inner"]["function"]["sig"]["inputs"][0][0] = "renamed"
        self.assertEqual(rust_items(document), found)
        document["index"]["4"]["inner"]["function"]["sig"]["output"] = None
        self.assertEqual([c["item"] for c in compare(found, rust_items(document), "rust", {})],
                         ["example::alias"])

    def test_wasm_reads_the_declaration_from_the_npm_tarball(self):
        with tempfile.TemporaryDirectory() as temp:
            package = Path(temp) / "package.tgz"
            with tarfile.open(package, "w:gz") as archive:
                for name, data in {
                    "package/package.json": b'{"types":"./types/browser.d.ts"}',
                    "package/types/browser.d.ts": b"export function send(payload: string): boolean;",
                    "package/types/node.d.ts": b"export function init(): void;",
                }.items():
                    member = tarfile.TarInfo(name)
                    member.size = len(data)
                    archive.addfile(member, io.BytesIO(data))
            self.assertEqual(wasm_surface(package), {"send": ["function (string):boolean"]})

    def test_removal_and_changed_signatures_break_but_added_overload_does_not(self):
        before = {"removed": ["()"], "changed": ["(string)"], "overload": ["()"]}
        after = {"new": ["()"], "changed": ["(number)"], "overload": ["()", "(string)"]}
        self.assertEqual([(c["item"], c["kind"], c["breaking"]) for c in compare(before, after, "wasm", {})],
                         [("changed", "changed", True), ("new", "added", False),
                          ("overload", "added", False), ("removed", "removed", True)])

    def test_allowlist_requires_reason_and_candidate_version(self):
        entry = {"surface": "rust", "item": "crate::old", "reason": "Announced removal",
                 "deprecatedIn": "1.1.0", "removableAfter": "1.2.0"}
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "api-allowlist.json"
            self.assertEqual(load_allowlist(path, "1.2.0"), {})
            path.write_text(json.dumps([entry]))
            self.assertEqual(load_allowlist(path, "1.2.0-beta.1"), {})
            allowed = load_allowlist(path, "1.2.0")
            self.assertEqual(compare({"crate::old": "module"}, {}, "rust", allowed)[0]["allowlist"], entry)
            path.write_text(json.dumps([{**entry, "reason": ""}]))
            with self.assertRaisesRegex(ValueError, "invalid API allowlist entry"):
                load_allowlist(path, "1.2.0")




class WideningTest(unittest.TestCase):
    def test_nullable_callback_and_optional_parameter_are_not_breaking(self):
        from api_diff import compare
        c = compare({"register_log_callback": "(LogCallback)->()", "send": "(u32)->()"},
                    {"register_log_callback": "(Option<LogCallback>)->()", "send": "(Option<u32>)->()"},
                    "c_abi", {})
        kinds = {change["item"]: change["kind"] for change in c}
        self.assertEqual(kinds, {"register_log_callback": "widened", "send": "changed"})
        w = compare({"leave_room": ["function ():void"], "f": ["function (string):void"]},
                    {"leave_room": ["function (?string|null):void"], "f": ["function (string,number):void"]},
                    "wasm", {})
        kinds = {change["item"]: (change["kind"], change["gated"]) for change in w}
        self.assertEqual(kinds, {"leave_room": ("widened", False), "f": ("changed", True)})

    def test_rust_changes_are_reported_but_not_gated(self):
        from api_diff import compare
        [change] = compare({"mistlib::EVENT_RAW": "const"}, {}, "rust", {})
        self.assertTrue(change["breaking"])
        self.assertFalse(change["gated"])


class AnnotationTest(unittest.TestCase):
    def test_rust_changes_warn_and_gated_changes_error(self):
        import contextlib
        from api_diff import print_annotations
        result = {"baselines": {"v1.0.0": {
            "rust": {"changes": [{"item": "mistlib::X", "kind": "removed", "breaking": True, "gated": False}]},
            "c_abi": {"changes": [{"item": "f", "kind": "changed", "breaking": True, "gated": True},
                                  {"item": "g", "kind": "added", "breaking": False, "gated": False}]}}}}
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(print_annotations(result), 2)
        self.assertIn("::warning title=Rust API vs v1.0.0::removed mistlib::X", out.getvalue())
        self.assertIn("::error title=C ABI vs v1.0.0::changed f", out.getvalue())


if __name__ == "__main__":
    unittest.main()
