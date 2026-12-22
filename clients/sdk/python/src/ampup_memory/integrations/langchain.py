"""AmpUp Memory as LangChain building blocks (`pip install "ampup-memory[langchain]"`): a retriever for chains and
pipelines, and the memory's tools for any agent that takes LangChain tools.

    from ampup_memory.integrations.langchain import AmpUpMemoryRetriever, memory_tools

    retriever = AmpUpMemoryRetriever()  # k=10 documents by default
    docs = retriever.invoke("what did we decide about the retry policy?")

    tools = memory_tools()  # search_memory and remember_memory
    agent = create_agent(model, tools=[*tools, ...])

Neither opens a memory session: for an agent whose every conversation should be one (advice before each answer,
the transcript kept at the end), use `ampup_memory.integrations.langgraph.LangGraphMemory`.
"""

from __future__ import annotations

import asyncio
from typing import Any

from langchain_core.callbacks import AsyncCallbackManagerForRetrieverRun, CallbackManagerForRetrieverRun
from langchain_core.documents import Document
from langchain_core.retrievers import BaseRetriever
from langchain_core.tools import BaseTool, StructuredTool
from pydantic import ConfigDict, PrivateAttr

from ampup_memory.client import AmpUpMemory, Hit, SearchResult
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation


class AmpUpMemoryRetriever(BaseRetriever):
    """What AmpUp Memory has that best matches a query, up to `k` `Document`s: what the query names and the source
    text that matches (pull requests, tickets, threads, notes, ...), then facts a graph walk from them reached.

    A source text's document is its title and best matching passage; its metadata holds its episode id (read the
    whole of it with `AmpUpMemory.episode`), kind, source, when it happened and its score. A fact's document is the
    fact (`entity predicate: value`, then the source text it was read from when the server has it); its metadata
    holds the fact's id, entity, predicate, value, when it held, its score and the episodes it came from. `memory`
    defaults to `AmpUpMemory.connect()`, made on first use.
    """

    model_config = ConfigDict(arbitrary_types_allowed=True)

    memory: AmpUpMemory | None = None
    k: int = 10
    timeout: float = 60

    _client: AmpUpMemory | None = PrivateAttr(default=None)

    def _memory(self) -> AmpUpMemory:
        if self.memory is not None:
            return self.memory
        if self._client is None:
            self._client = AmpUpMemory.connect(timeout=self.timeout)
        return self._client

    def _get_relevant_documents(self, query: str, *, run_manager: CallbackManagerForRetrieverRun) -> list[Document]:
        return documents(self._memory().search(query, self.k))[: self.k]

    async def _aget_relevant_documents(
        self, query: str, *, run_manager: AsyncCallbackManagerForRetrieverRun
    ) -> list[Document]:
        # The client is synchronous: off the event loop, so a slow memory doesn't stall it.
        found = await asyncio.to_thread(self._memory().search, query, self.k)
        return documents(found)[: self.k]


def documents(found: SearchResult) -> list[Document]:
    """A search's answer as LangChain `Document`s, in its order: what the query names, the source text, the facts."""
    items = [*(found.get("named") or []), *(found.get("passages") or [])]
    return [*(item_document(i) for i in items), *(document(h) for h in found.get("hits") or [])]


def item_document(item: dict[str, Any]) -> Document:
    """One source text a search found (a pull request, ticket, thread, note, ...) as a LangChain `Document`."""
    # An item with no title of its own is titled by its source, which the metadata has already.
    title = item.get("title") if item.get("title") != item.get("source") else None
    text = item.get("text") or ""
    content = f"{title}\n\n{text}" if title and text and title != text else text or title or ""
    keys = ("episode_id", "kind", "title", "source", "source_kind", "occurred_at", "score", "document", "state")
    metadata: dict[str, Any] = {k: item[k] for k in keys if item.get(k) is not None}
    return Document(page_content=content, metadata=metadata, id=item.get("episode_id"))


def document(hit: Hit) -> Document:
    """One fact a search found as a LangChain `Document`."""
    fact = " ".join(str(p) for p in (hit.get("entity"), hit.get("predicate")) if p)
    value = hit.get("value")
    text = f"{fact}: {value}" if value is not None and value != "" else fact
    quote = hit.get("quote")
    if quote:
        text = f"{text}\n\n{quote}"
    keys = ("fact_id", "entity", "predicate", "value", "valid_from", "valid_to", "score", "written_by")
    metadata: dict[str, Any] = {k: hit[k] for k in keys if hit.get(k) is not None}  # type: ignore[literal-required]
    metadata["source_episodes"] = list(hit.get("source_episodes") or [])
    return Document(page_content=text, metadata=metadata, id=hit.get("fact_id"))


def memory_tools(memory: AmpUpMemory | None = None, *, source: str = "langchain") -> list[BaseTool]:
    """`search_memory` and `remember_memory`, the memory's own tools, for any agent that takes LangChain tools.

    `remember_memory` keeps a note as the server's own tool does (the user's own until at least three people have
    said the same, where the server knows who is asking). `source` names your app in what it keeps. A memory that is
    down never stops the agent: the tool answers that it failed. `memory` defaults to `AmpUpMemory.connect()`.
    """
    c = Conversation(memory, harness=source)
    return [
        StructuredTool.from_function(
            func=c.search, coroutine=c.asearch, name="search_memory", description=SEARCH_DESCRIPTION
        ),
        StructuredTool.from_function(
            func=c.remember, coroutine=c.aremember, name="remember_memory", description=REMEMBER_DESCRIPTION
        ),
    ]
