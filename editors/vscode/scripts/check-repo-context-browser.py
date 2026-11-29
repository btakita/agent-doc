#!/usr/bin/env python3
"""Run the Explorer webview in headless Chromium with the VS Code message API stubbed."""

import argparse
import json
import re
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.error import URLError
from urllib.parse import quote
from urllib.request import Request, urlopen


EDITOR = Path(__file__).resolve().parents[1]


class Browser:
    def __init__(self, url, session):
        self.url = f"{url}/session/{session}"

    def call(self, endpoint, body=None, method=None):
        return webdriver(self.url + endpoint, body, method)

    def script(self, body, *args):
        return self.call("/execute/sync", {"script": body, "args": args})

    def load(self, state=None):
        panel = (EDITOR / "src/repoContextExplorer.ts").read_text(encoding="utf-8")
        markup = re.search(r"`(<!doctype html>.*?</html>)`", panel, re.S)[1]
        markup = markup.replace("${panel.webview.cspSource}", "'none'")
        markup = markup.replace("${nonce}", "qualification")
        script = (EDITOR / "media/repoContext.js").read_text(encoding="utf-8")
        initial = json.dumps(state).replace("<", "\\u003c")
        bootstrap = f"""
            window.outbound = [];
            window.webviewState = {initial};
            window.acquireVsCodeApi = () => ({{
                getState: () => webviewState,
                setState: state => window.webviewState = state,
                postMessage: message => outbound.push(message),
            }});
            window.deliver = data => window.dispatchEvent(new MessageEvent('message', {{data}}));
        """
        markup = re.sub(
            r'<script[^>]*src="\$\{script\}"[^>]*></script>',
            lambda _: f'<script nonce="qualification">{bootstrap}{script}</script>',
            markup,
        )
        self.call("/url", {"url": "data:text/html;charset=utf-8," + quote(markup)})
        assert self.script("return outbound[0]?.type;") == "ready"

    def deliver(self, message):
        self.script("deliver(arguments[0]);", message)

    def cdp(self, command, params):
        return self.call("/goog/cdp/execute", {"cmd": command, "params": params})


def webdriver(url, body=None, method=None):
    data = None if body is None else json.dumps(body).encode()
    request = Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        return json.load(response)["value"]


def publish(browser, revision, results, related, instance="explorer-test"):
    template = json.loads((EDITOR / "media/repoContextView.json").read_text(encoding="utf-8"))
    for group, rows, action in (("results", results, "select"), ("related", related, "openLink")):
        nodes = template["definition"]["nodes"]
        nodes[group]["children"] = [row["id"] for row in rows]
        for row in rows:
            nodes[row["id"]] = {"role": "button", "text": row["name"]}
            template["actions"][row["id"]] = {"activate": action}
    browser.deliver({
        "type": "view",
        "revision": {**template, "version": 1, "view_instance": instance, "revision": revision},
    })


def qualify(browser):
    def row(identity, name):
        return {"id": identity, "file": f"{name}.rs", "line": 1, "endLine": 1, "name": name}

    first, second, third = row("results:a", "alpha"), row("results:b", "beta"), row("results:c", "gamma")
    link, other_link = row("related:a", "reference"), row("related:b", "caller")
    results = [first, second]
    browser.load()
    publish(browser, 1, results, [link])
    browser.deliver({"type": "results", "items": results})
    browser.deliver({"type": "selection", "item": first, "links": [link]})
    browser.script("""
        window.firstRow = document.querySelector('#results li');
        window.firstLink = document.querySelector('#related li');
        window.draft = document.getElementById('question');
        window.composition = [];
        for (const type of ['compositionstart', 'compositionupdate', 'compositionend']) {
            draft.addEventListener(type, event => composition.push(event.type));
        }
        draft.value = 'draft';
        draft.focus();
        draft.setSelectionRange(2, 2);
    """)
    browser.cdp("Input.imeSetComposition", {"text": "入力", "selectionStart": 1, "selectionEnd": 1})
    draft_state = """
        return {focused: document.activeElement === draft, text: draft.value,
                caret: [draft.selectionStart, draft.selectionEnd], composition: composition.slice()};
    """
    before = browser.script(draft_state)
    assert before == {"focused": True, "text": "dr入力aft", "caret": [3, 3],
                      "composition": ["compositionstart", "compositionupdate"]}, before

    browser.deliver({"type": "results", "items": [], "loading": True})
    publish(browser, 2, [second, first, third], [other_link, link])
    browser.deliver({"type": "results", "items": [first, second, third]})
    browser.deliver({"type": "selection", "item": first, "links": [link, other_link]})
    browser.deliver({"type": "answer", "body": "A result arrived.", "source": first})
    publish(browser, 1, results, [link])
    assert browser.script(draft_state) == before
    assert browser.script("""
        return document.querySelectorAll('#results li')[1] === firstRow &&
               document.querySelectorAll('#related li')[1] === firstLink &&
               document.querySelector('#results li button').innerText.startsWith('beta');
    """)
    browser.script("document.getElementById('ask-form').requestSubmit();")
    assert browser.script("return outbound.length;") == 1

    browser.cdp("Input.insertText", {"text": "入力"})
    assert browser.script("return composition.at(-1);") == "compositionend"
    browser.script("document.getElementById('ask-form').requestSubmit();")
    frame = browser.script("return outbound.at(-1);")
    assert frame["type"] == "view-event", frame
    pending = frame["frame"]
    assert pending["displayed_revision"] == 2 and pending["node_id"] == "submit-question", pending
    assert pending["event"] == "submit" and pending["payload"] == "dr入力aft", pending
    assert browser.script("return outbound.length;") == 2
    state = browser.script("return webviewState;")
    browser.script("draft.value = 'a later draft';")
    browser.deliver({"type": "asked", "event_id": pending["event_id"], "file": "sample.md"})
    assert browser.script("return draft.value;") == "a later draft"
    browser.deliver({"type": "settled", "event_id": pending["event_id"]})
    assert browser.script("return document.getElementById('view-history').hidden;")
    browser.deliver({"type": "view-history", "entries": [
        {
            "id": 1, "kind": "route", "node": "submit-question", "event": "submit", "displayedRevision": 2,
            "outcome": {"status": "accepted", "action": "ask"},
        },
        {
            "id": 2, "kind": "projection", "update": "revision", "revision": 3, "epoch": 1,
            "changedProperties": ["submit-question.disabled"],
        },
    ]})
    assert browser.script("""
        const history = document.getElementById('view-history');
        const rows = document.getElementById('view-history-rows');
        const details = document.getElementById('view-history-details');
        const count = outbound.length;
        history.querySelector('summary').click();
        rows.value = '2';
        rows.dispatchEvent(new Event('change'));
        const projection = details.textContent;
        rows.value = '1';
        rows.dispatchEvent(new Event('change'));
        return history.open && !history.hidden && rows.options[0].textContent === 'submit-question · submit · Accepted' &&
               projection.includes('submit-question.disabled') && details.textContent.includes('Displayed revision: 2') &&
               details.textContent.includes('Receiver outcome: Accepted') && draft.value === 'a later draft' &&
               outbound.length === count;
    """)
    browser.script("firstRow.querySelector('button').click();")
    activation = browser.script("return outbound.at(-1).frame;")
    assert activation["node_id"] == first["id"] and activation["displayed_revision"] == 2, activation
    assert activation["event"] == "activate" and activation["payload"] is None, activation

    browser.load(state)
    publish(browser, 3, [second, first], [link])
    assert browser.script("return outbound.slice(1);") == [frame]
    browser.deliver({"type": "settled", "event_id": "a-different-event"})
    assert browser.script("return webviewState.pendingViewEvent;") == pending
    browser.deliver({"type": "settled", "event_id": pending["event_id"]})
    publish(browser, 3, [second, first], [link])
    assert browser.script("return webviewState.pendingViewEvent === null && outbound.length === 2;")

    browser.load(state)
    publish(browser, 1, results, [], instance="different-explorer")
    assert browser.script("return webviewState.pendingViewEvent === null && outbound.length === 1;")


def qualify_field(browser, spec):
    fixture = json.loads((spec / "conformance/view/field_change.json").read_text(encoding="utf-8"))
    assert [(step["node"], step["event"]) for step in fixture["steps"]] == [
        ("input", "change"), ("input", "submit"), ("input", "change"),
    ]
    evaluator = subprocess.run(
        ["node", "--input-type=module", "-e", """
            import { build } from 'esbuild';
            const result = await build({
                stdin: { contents: "export { View } from '@lazily-hub/lazily-js/view';", resolveDir: process.cwd() },
                bundle: true, format: 'iife', globalName: 'LazilyFixture', platform: 'browser', write: false,
            });
            process.stdout.write(result.outputFiles[0].text);
        """],
        cwd=EDITOR, check=True, text=True, stdout=subprocess.PIPE,
    ).stdout
    markup = '<form id="form"><input id="field"><button>Submit</button></form><button id="other">Other</button><span id="caption"></span>'
    browser.call("/url", {"url": "data:text/html;charset=utf-8," + quote(markup)})
    browser.script(evaluator + """
        const fixture = arguments[0];
        const view = LazilyFixture.View.install(fixture.view);
        const field = document.getElementById('field');
        const caption = document.getElementById('caption');
        const observe = trace => {
            const expressions = view.expressionsJson();
            caption.textContent = expressions['caption.text'];
            caption.hidden = expressions['caption.hidden'];
            return { signals: view.signalsJson(), expressions, chart: view.chartJson(), trace,
                     caption: caption.textContent, hidden: caption.hidden };
        };
        field.value = fixture.signals.name;
        window.fieldObservations = [observe([])];
        field.addEventListener('change', () => fieldObservations.push(observe(view.dispatch('input', 'change', field.value))));
        document.getElementById('form').addEventListener('submit', event => {
            event.preventDefault();
            fieldObservations.push(observe(view.dispatch('input', 'submit', null)));
        });
    """, fixture)

    def state(step):
        return {
            **{key: step[key] for key in ("signals", "expressions", "chart", "trace")},
            "caption": step["expressions"]["caption.text"],
            "hidden": step["expressions"]["caption.hidden"],
        }

    expected = [state(fixture)]
    assert browser.script("return fieldObservations;") == expected
    field = browser.call("/element", {"using": "css selector", "value": "#field"})
    field_id = field["element-6066-11e4-a52e-4f735466cecf"]
    for step in fixture["steps"]:
        browser.script("document.getElementById('field').focus();")
        if step["event"] == "change":
            browser.script("document.getElementById('field').select();")
            browser.cdp("Input.insertText", {"text": step["value"]})
            browser.script("document.getElementById('other').focus();")
        else:
            browser.call(f"/element/{field_id}/value", {"text": "\ue007"})
        expected.append(state(step))
        actual = browser.script("return fieldObservations;")
        assert actual == expected, actual


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", default="chromium")
    parser.add_argument("--driver", default="chromedriver")
    parser.add_argument("--spec", type=Path, help="Replay the pinned field fixture with the installed Lazily View package")
    args = parser.parse_args()
    binary = shutil.which(args.browser)
    if not binary or not shutil.which(args.driver):
        parser.error("Chromium and its matching ChromeDriver are required")
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    base = f"http://127.0.0.1:{port}"
    with tempfile.TemporaryDirectory(prefix="agent-doc-explorer-browser-") as profile:
        with subprocess.Popen([args.driver, f"--port={port}"], stdout=subprocess.DEVNULL) as driver:
            try:
                for _ in range(100):
                    try:
                        webdriver(base + "/status")
                        break
                    except URLError:
                        time.sleep(0.05)
                else:
                    raise TimeoutError("ChromeDriver did not become ready")
                options = {
                    "binary": binary,
                    "args": ["--headless=new", "--disable-dev-shm-usage", f"--user-data-dir={profile}"],
                }
                session = webdriver(base + "/session", {
                    "capabilities": {"alwaysMatch": {"browserName": "chrome", "goog:chromeOptions": options}},
                })
                browser = Browser(base, session["sessionId"])
                try:
                    qualify(browser)
                    if args.spec:
                        qualify_field(browser, args.spec)
                finally:
                    browser.call("", method="DELETE")
            finally:
                driver.terminate()
    print("Explorer webview: keyed rows, focus, caret, IME, draft preservation, replay and inspector passed.")
    if args.spec:
        print("Standalone field: all committed edits and Enter matched the pinned Lazily View fixture.")


if __name__ == "__main__":
    main()
