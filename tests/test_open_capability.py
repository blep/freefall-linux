"""`open "Name"` is a client capability (session.create `capabilities: ["open"]`):
a client that implements it gets the command in the planner prompt and the
shortcut line stops sending the model to the system app search. A client
without it (the Linux client before the launcher, the terminal runner) keeps
the prompt it had."""

import asyncio

import pytest

from freefall.brain.prompt import BACKGROUND_HINT, BACKGROUND_HINT_LINUX, system_prompt
from freefall.config import Config
from freefall.server.dispatch import RECOVERY_HINTS, recoverable
from freefall.server.session import Session
from brain_host import as_brain_host

APP_SEARCH = {
    "macos": "cmd+space opens Spotlight",
    "windows": "Press win to open Start",
    "linux": "open the app search",
}
EXAMPLE = {"macos": 'open "Safari"', "windows": 'open "Notepad"', "linux": 'open "Firefox"'}


@pytest.mark.parametrize("platform", ["macos", "windows", "linux"])
def test_a_client_with_open_gets_the_command_and_no_app_search(platform):
    baseline = system_prompt(platform=platform)  # the terminal runner: no `open`
    assert APP_SEARCH[platform] in baseline, "the baseline prompt suggests the app search"

    prompt = system_prompt(platform=platform, app_client=True, can_open=True)
    assert 'open "Name"' in prompt and 'write open "Name"' in prompt
    assert EXAMPLE[platform] in prompt
    assert APP_SEARCH[platform] not in prompt
    # The commands the prompt names parse.
    from freefall.commands import parse_line

    assert parse_line('open "Firefox"', width=1280, height=800) is not None


@pytest.mark.parametrize("platform", ["windows", "linux"])
def test_without_the_capability_the_prompt_is_unchanged(platform):
    assert system_prompt(platform=platform, app_client=True) == system_prompt(platform=platform)
    assert 'open "Name"' not in system_prompt(platform=platform, app_client=True)


def test_guide_mode_never_lists_open():
    for platform in ("macos", "windows", "linux"):
        prompt = system_prompt(platform=platform, app_client=True, can_open=True, guide=True)
        assert 'open "Name"' not in prompt


def test_an_ambiguous_open_is_a_recoverable_refusal():
    hint = recoverable("open_ambiguous: firefox, org.mozilla.firefox", "background")
    assert hint == RECOVERY_HINTS["open_ambiguous"]
    assert "desktop ID" in hint
    assert recoverable("open_not_found", "dry-run") == RECOVERY_HINTS["open_not_found"]


def test_session_create_reads_the_open_capability(monkeypatch):
    as_brain_host(monkeypatch, "linux")

    async def create(**extra):
        s = Session(Config(provider="fake", decider="fake"))
        try:
            await s.create({"mode": "dry-run", "modes": ["dry-run"], **extra})
            s.local = False  # a client connection, not the terminal runner
            return s.brain().cfg.can_open
        finally:
            s.tasks.close()

    assert asyncio.run(create(platform="linux", capabilities=["ax.query", "open"])) is True
    assert asyncio.run(create(platform="linux", capabilities=["ax.query"])) is False
    assert asyncio.run(create(platform="linux")) is False


def test_a_linux_background_session_is_told_to_act_by_element(monkeypatch):
    as_brain_host(monkeypatch, "linux")

    async def hints(platform):
        s = Session(Config(provider="fake", decider="fake"))
        try:
            await s.create(
                {
                    "mode": "background",
                    "modes": ["dry-run", "background"],
                    "platform": platform,
                    "target_app": "konsole",
                    "capabilities": ["ax.query", "ax.elements", "open"],
                }
            )
            s.local = False
            return list(s.brain(planning=True).hints)
        finally:
            s.tasks.close()

    assert BACKGROUND_HINT_LINUX in asyncio.run(hints("linux"))
    assert BACKGROUND_HINT in asyncio.run(hints("macos"))
    assert BACKGROUND_HINT not in asyncio.run(hints("linux"))
    assert "press #N" in BACKGROUND_HINT_LINUX and 'open "Name"' in BACKGROUND_HINT_LINUX
