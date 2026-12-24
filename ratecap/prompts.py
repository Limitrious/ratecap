"""The questions: themed prompts, menus that can go back, pick lists, and headings."""
from __future__ import annotations

__lazy_modules__ = ["questionary"]

import questionary
from prompt_toolkit.application import Application
from prompt_toolkit.key_binding import KeyBindings
from prompt_toolkit.keys import Keys
from questionary.prompts.common import InquirerControl, create_inquirer_layout

from .common import ACCENT, GOOD, console

def ask(question):
    """questionary returns None on Ctrl+C - turn that into a real KeyboardInterrupt."""
    answer = question.ask()
    if answer is None:
        raise KeyboardInterrupt
    return answer


_QSTYLE = None


def _style():
    global _QSTYLE
    if _QSTYLE is None:
        _QSTYLE = questionary.Style([
            ("qmark", f"fg:{ACCENT} bold"), ("question", "bold"), ("answer", f"fg:{ACCENT} bold"),
            ("pointer", f"fg:{ACCENT} bold"), ("highlighted", f"fg:{ACCENT} bold"), ("selected", f"noreverse fg:{GOOD}"),
            ("separator", "fg:#6c6c6c"), ("instruction", "fg:#808080"), ("text", ""),
            ("disabled", "fg:#858585 italic"),
            ("completion-menu", "bg:#303030 #d0d0d0"),
            ("completion-menu.completion.current", f"noreverse bg:{ACCENT} #000000"),
        ])
    return _QSTYLE


def qselect(*a, **k):
    k.setdefault("style", _style())
    k.setdefault("pointer", ">")
    question = questionary.select(*a, **k)
    # questionary marks the default choice as "selected" and leaves it colored when the pointer moves away
    for control in question.application.layout.find_all_controls():
        if isinstance(control, InquirerControl):
            control.selected_options = []
    return question


def qtext(*a, **k):
    k.setdefault("style", _style())
    return questionary.text(*a, **k)


def qconfirm(*a, **k):
    k.setdefault("style", _style())
    return questionary.confirm(*a, **k)


def qpath(*a, **k):
    k.setdefault("style", _style())
    return questionary.path(*a, **k)


BACK = object()          # sentinel: "go back one question" in one of those flows


def qselect_back(message: str, choices: list, back_ok: bool = True, default=None):
    """qselect with a "<< Back" choice appended when back_ok. `choices` may hold raw values, (label, value)
    pairs, or questionary.Choice objects; returns BACK if the person picks it instead of a real answer."""
    opts = []
    for c in choices:
        if isinstance(c, questionary.Choice):
            opts.append(c)
        elif isinstance(c, tuple):
            opts.append(questionary.Choice(c[0], c[1]))
        else:
            opts.append(questionary.Choice(str(c), c))
    if back_ok:
        opts.append(questionary.Choice("<< Back", BACK))
    if not any(c.value == default for c in opts):       # for example a hand-edited config.json
        default = None
    return ask(qselect(message, choices=opts, default=default))


def back_validate(fn):
    """Wrap a qtext validator so typing b/back always passes, letting qtext_back return BACK for it."""
    return lambda t: True if t.strip().lower() in ("b", "back") else fn(t)


def qtext_back(message: str, default: str = "", validate=None, back_ok: bool = True) -> str:
    """Text input where typing b or back returns BACK. The field starts EMPTY (not pre-filled with
    `default`), so b/back is always one clean keystroke rather than needing to clear a pre-filled value
    first; pressing Enter with nothing typed returns `default` itself, when there's no stricter validator
    saying otherwise."""
    parts = []
    if default and not validate:
        parts.append(f"Enter for {default}")
    if back_ok:
        parts.append("b to go back")
    hint = f"  [{', '.join(parts)}]" if parts else ""
    v = back_validate(validate) if validate else None
    raw = ask(qtext(f"{message}{hint}", default="", validate=v) if v else qtext(f"{message}{hint}", default=""))
    if back_ok and raw.strip().lower() in ("b", "back"):
        return BACK
    return raw if raw.strip() else default


class _PickList(InquirerControl):
    """A checkbox list where the line under the pointer is highlighted even when it is ticked."""

    def _get_choice_tokens(self):
        here, out = False, []
        for style, text, *rest in super()._get_choice_tokens():
            here = style == "class:pointer" or here and text != "\n"
            ticked_title = here and style == "class:selected" and not text.startswith("\u25cf")
            out.append(("class:highlighted" if ticked_title else style, text, *rest))
        return out


def qcheckbox_range(message: str, labels: list, back_ok: bool = True):
    """Like qcheckbox, with two extras: Shift+Down/Shift+Up drag-selects a range from the last place Space
    was pressed (like Shift-click in a file manager), and Escape returns BACK instead of the selection,
    when back_ok. Returns the chosen indexes (sorted), or BACK."""
    choices = [questionary.Choice(lbl, i) for i, lbl in enumerate(labels)]
    ic = _PickList(choices, None, pointer=">")
    anchor = None            # where a Shift selection starts: the last Space, or the cursor if Space wasn't used

    def instruction():
        return ("(Space selects, Shift+Up/Down extends the selection, a = all, i = invert, "
                f"Enter = confirm{', Esc = back' if back_ok else ''})")

    def get_prompt_tokens():
        tokens = [("class:qmark", "?"), ("class:question", f" {message} ")]
        if ic.is_answered:
            tokens.append(("class:answer", f"done ({len(ic.selected_options)} selected)"))
        else:
            tokens.append(("class:instruction", instruction()))
        return tokens

    def selected_values():
        return [c.value for c in ic.get_selected_values()]

    def extend(step: int):
        nonlocal anchor
        if anchor is None:
            anchor = ic.pointed_at
        target = ic.pointed_at + step
        if 0 <= target < len(ic.choices):       # stop at the ends, wrapping around would select the whole list
            ic.pointed_at = target
        lo, hi = sorted((anchor, ic.pointed_at))
        for i in range(lo, hi + 1):
            v = ic.choices[i].value
            if v not in ic.selected_options:
                ic.selected_options.append(v)

    bindings = KeyBindings()

    @bindings.add(Keys.ControlQ, eager=True)
    @bindings.add(Keys.ControlC, eager=True)
    def _ctrlc(event):
        event.app.exit(exception=KeyboardInterrupt, style="class:aborting")

    if back_ok:
        @bindings.add(Keys.Escape, eager=True)
        def _esc(event):
            ic.is_answered = True
            event.app.exit(result=BACK)

    @bindings.add(" ", eager=True)
    def _toggle(event):
        nonlocal anchor
        v = ic.get_pointed_at().value
        if v in ic.selected_options:
            ic.selected_options.remove(v)
        else:
            ic.selected_options.append(v)
        anchor = ic.pointed_at

    @bindings.add("a", eager=True)
    def _all(event):
        if len(ic.selected_options) == len(ic.choices):
            ic.selected_options = []
        else:
            ic.selected_options = [c.value for c in ic.choices]

    @bindings.add("i", eager=True)
    def _invert(event):
        ic.selected_options = [c.value for c in ic.choices if c.value not in ic.selected_options]

    @bindings.add(Keys.Down, eager=True)
    @bindings.add("j", eager=True)
    def _down(event):
        ic.select_next()

    @bindings.add(Keys.Up, eager=True)
    @bindings.add("k", eager=True)
    def _up(event):
        ic.select_previous()

    @bindings.add(Keys.ShiftDown, eager=True)
    def _shift_down(event):
        extend(1)

    @bindings.add(Keys.ShiftUp, eager=True)
    def _shift_up(event):
        extend(-1)

    @bindings.add(Keys.ControlM, eager=True)
    def _enter(event):
        ic.is_answered = True
        event.app.exit(result=selected_values())

    @bindings.add(Keys.Any)
    def _other(event):
        pass

    app = Application(layout=create_inquirer_layout(ic, get_prompt_tokens),
                      key_bindings=bindings, style=_style())
    result = ask(questionary.Question(app))
    return result if result is BACK else sorted(result)


def section(title: str) -> None:
    console.print()
    console.rule(f"[accent.bold]{title}[/]", style="accent.dim", align="left")


def kv(label: str, value: str) -> None:
    console.print(f"  [dim]{label:<12}[/] {value}")


def choose_items(labels: list, noun: str) -> list:
    """For bulk jobs: process everything or pick specific items. Returns the chosen indexes in order.
    On the pick list: Space selects, Shift+Up/Down drag-selects a range, Escape goes back to this question."""
    n = len(labels)
    if n < 2:
        return list(range(n))
    while True:
        mode = ask(qselect(f"Process all {n} {noun}, or choose specific ones?", choices=[
            questionary.Choice(f"All {n} {noun}", "all"),
            questionary.Choice("Choose specific ones", "pick"),
        ]))
        if mode == "all":
            return list(range(n))
        while True:
            picked = qcheckbox_range("Pick which ones", labels)
            if picked is BACK:
                break                 # back to "all or pick"
            if picked:
                return picked
            console.print("[yellow]Nothing selected, pick at least one[/yellow]")
