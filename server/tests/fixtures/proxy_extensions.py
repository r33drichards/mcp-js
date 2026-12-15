"""An in-memory FastMCP task producer and its client-side interoperability check."""

import asyncio
import sys
from contextlib import aclosing
from pathlib import Path

from fastmcp import FastMCP
from fastmcp_events import (
    EventsExtension,
    list_events,
    poll_events_mcp,
    subscribe_events,
)
from fastmcp_tasks import TasksExtension, call_tool_task
from pydantic import BaseModel


def serve(journal: Path):
    server = FastMCP("jobs")
    server.add_extension(TasksExtension(url="memory://"))
    events = EventsExtension()
    server.add_extension(events)

    @events.event("job.finished")
    class Finished(BaseModel):
        """A job finished."""

        number: int

        def for_subscription(self, number: int):
            return self if self.number == number else None

    @server.tool(task=True)
    async def finish(number: int) -> str:
        """Complete a job in the worker and publish its completion."""
        result = Finished(number=number)
        with journal.open("a", encoding="utf-8") as log:
            print(result.model_dump_json(), file=log)
        await events.emit(result, event_id=f"job-{number}")
        return f"finished {number}"

    server.run(transport="stdio", show_banner=False)


async def check_extensions(client):
    name = "jobs__job.finished"
    catalog = {item.name: item for item in await list_events(client)}
    assert {"poll", "push"} <= set(catalog[name].delivery)
    args = {"number": 42}
    start = await poll_events_mcp(client, name, args)
    assert not start.events and start.cursor

    handle = await call_tool_task(client, "jobs__finish", args)
    assert handle.task_id.startswith("remote-")
    status = await handle.wait(timeout=15)
    assert status.task_id == handle.task_id and status.status == "completed"
    result = await handle.result()
    assert result.content[0].text == "finished 42"

    page = await poll_events_mcp(client, name, args, cursor=start.cursor)
    assert len(page.events) == 1
    occurrence = page.events[0]
    assert occurrence.name == name and occurrence.event_id == "job-42"
    assert occurrence.data == {"number": 42}
    assert page.cursor and page.cursor != start.cursor

    # Replay from the original position to avoid racing subscription startup.
    replay = subscribe_events(client, name, args, cursor=start.cursor, delivery="push")
    async with asyncio.timeout(10), aclosing(aiter(replay)) as stream:
        pushed = await anext(stream)
        assert pushed.name == name and pushed.event_id == occurrence.event_id
        assert pushed.data == occurrence.data


if __name__ == "__main__":
    serve(Path(sys.argv[1]))
