"""Colors of the menus and of printed lines."""
import pytest
import questionary
from prompt_toolkit.application import create_app_session
from prompt_toolkit.input import DummyInput
from prompt_toolkit.output import DummyOutput
from prompt_toolkit.styles import default_ui_style, merge_styles
from questionary.prompts.common import InquirerControl
from questionary.styles import merge_styles_default

from ratecap import prompts
from ratecap.common import console


def lines(control):
    """[(text, its styles)] for each line of a menu."""
    out, row = [], []
    for style, text, *_ in [*control._get_choice_tokens(), ("", "\n")]:
        if text == "\n":
            out.append(("".join(t for _, t in row).strip(), {s for s, t in row if t.strip()}))
            row = []
        else:
            row.append((style, text))
    return out


@pytest.fixture(autouse=True)
def no_console():
    """Menus need a console, and there is none on GitHub's Windows machines."""
    with create_app_session(input=DummyInput(), output=DummyOutput()):
        yield


def test_only_the_line_under_the_pointer_is_colored():
    question = prompts.qselect("Pick", choices=["a", "b", "c"], default="b")
    control = next(c for c in question.application.layout.find_all_controls() if isinstance(c, InquirerControl))
    assert [s for _, s in lines(control)] == [{"class:text"}, {"class:pointer", "class:highlighted"}, {"class:text"}]
    control.select_next()
    assert [s for _, s in lines(control)] == [{"class:text"}, {"class:text"}, {"class:pointer", "class:highlighted"}]


def test_a_ticked_line_under_the_pointer_is_highlighted():
    ic = prompts._PickList([questionary.Choice(x, x) for x in "ab"], None, pointer=">")
    ic.selected_options = ["a", "b"]
    first, second = lines(ic)
    assert "class:highlighted" in first[1] and second[1] == {"class:selected"}


def test_ticked_lines_are_not_a_solid_block():
    style = merge_styles([default_ui_style(), merge_styles_default([prompts._style()])])
    attrs = style.get_attrs_for_style_str("class:selected")
    assert not attrs.reverse and attrs.color == "5fd75f"


@pytest.mark.parametrize("name", ["clip 12 of 30.mp4", "C:\\Videos\\2024", "it's 'quoted' (1).mp4", "a :fire: b"])
def test_names_are_printed_in_one_color(name):
    assert console.render_str(name).plain == name and not console.render_str(name).spans
