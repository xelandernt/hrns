"""Opt-in ACP v1 updates and the associated fallback behavior."""

from .peer import as_object
from .v1 import V1Case, json_array, message_text


class UpdatesTests(V1Case):
    async def test_plan_operations_advertise_and_remove_the_same_plan(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/agent-plan#plan-operations
        await self.initialize(plan={})
        session_id = await self.new_session()
        await self.prompt(session_id, "Write a plan")
        await self.prompt(session_id, "Clear the plan")
        updates = self.peer.updates(session_id)
        plan = as_object(
            next(row for row in updates if row["sessionUpdate"] == "plan_update")["plan"]
        )
        self.assertEqual(plan["type"], "items")
        self.assertEqual(
            plan["entries"],
            [
                {"content": "Check ACP frames", "priority": "high", "status": "in_progress"},
            ],
        )
        removed = [row for row in updates if row["sessionUpdate"] == "plan_removed"]
        self.assertEqual([row["planId"] for row in removed], [plan["planId"]])

    async def test_plan_without_opt_in_falls_back_to_legacy_checklist(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/agent-plan#plan-operations
        await self.initialize()
        session_id = await self.new_session()
        await self.prompt(session_id, "Write a plan")
        updates = self.peer.updates(session_id)
        kinds = [row["sessionUpdate"] for row in updates]
        self.assertNotIn("plan_update", kinds)
        self.assertNotIn("plan_removed", kinds)
        self.assertIn("plan", kinds)

    async def test_advertised_command_runs_as_prompt_and_notice_is_live_only(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/slash-commands#running-commands
        # https://agentclientprotocol.com/rfds/session-notices
        await self.initialize(session={"notices": {}})
        session_id = await self.new_session()
        result = await self.prompt(session_id, "/compact")
        self.assertEqual(result["stopReason"], "end_turn")
        updates = self.peer.updates(session_id)
        commands = [
            as_object(command)
            for update in updates
            if update["sessionUpdate"] == "available_commands_update"
            for command in json_array(update["availableCommands"])
        ]
        self.assertIn("compact", [command["name"] for command in commands])
        notices = [row for row in updates if row["sessionUpdate"] == "notice"]
        self.assertTrue(notices)
        self.assertEqual(notices[-1]["severity"], "info")
        self.assertTrue(notices[-1]["title"])
        start = len(self.peer.messages)
        await self.peer.call("session/load", sessionId=session_id, **self.setup_params)
        self.assertNotIn(
            "notice", [row["sessionUpdate"] for row in self.peer.updates(session_id, since=start)]
        )

    async def test_notice_is_gated_on_client_capability(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-notices
        await self.initialize()
        session_id = await self.new_session()
        await self.prompt(session_id, "/compact")
        updates = self.peer.updates(session_id)
        self.assertNotIn("notice", [row["sessionUpdate"] for row in updates])

    async def test_compaction_reports_a_terminal_status_for_the_same_id(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-compaction
        await self.initialize(session={"compaction": {}})
        session_id = await self.new_session()
        for index in range(3):
            await self.prompt(session_id, f"Turn {index}")
        start = len(self.peer.messages)
        await self.prompt(session_id, "/compact")
        updates = self.peer.updates(session_id, since=start)
        compactions = [row for row in updates if row["sessionUpdate"] == "compaction_update"]
        self.assertEqual([row["status"] for row in compactions], ["in_progress", "completed"])
        self.assertEqual(compactions[0]["compactionId"], compactions[-1]["compactionId"])

    async def test_announced_child_precedes_its_updates_live_and_in_replay(self) -> None:
        # https://agentclientprotocol.com/rfds/subagents#announcing-and-updating-an-association
        await self.initialize(subagents={})
        parent = await self.new_session()
        await self.prompt(parent, "Delegate work")
        child = self.check_child_order(parent, 0)
        start = len(self.peer.messages)
        await self.peer.call("session/load", sessionId=parent, **self.setup_params)
        self.assertEqual(self.check_child_order(parent, start), child)

    async def test_child_updates_are_gated_live_and_in_replay(self) -> None:
        # https://agentclientprotocol.com/rfds/subagents#capability-negotiation
        await self.initialize()
        parent = await self.new_session()
        await self.prompt(parent, "Delegate work")
        await self.peer.call("session/load", sessionId=parent, **self.setup_params)
        for message in self.peer.messages:
            if message.get("method") != "session/update":
                continue
            params = as_object(message["params"])
            self.assertEqual(params["sessionId"], parent)
            self.assertNotIn(
                as_object(params["update"])["sessionUpdate"],
                {"subagent_update", "session_message", "session_message_chunk"},
            )

    def check_child_order(self, parent: str, since: int) -> str:
        child: str | None = None
        for message in self.peer.messages[since:]:
            if message.get("method") != "session/update":
                continue
            params = as_object(message["params"])
            update = as_object(params["update"])
            if params["sessionId"] == parent and update["sessionUpdate"] == "subagent_update":
                child_id = update["sessionId"]
                assert isinstance(child_id, str)
                child = child or child_id
                self.assertEqual(child, child_id)
            if params["sessionId"] != parent:
                self.assertEqual(
                    params["sessionId"], child, "Child update preceded its association"
                )
        self.assertIsNotNone(child)
        assert child is not None
        self.assertIn(
            "Child fixture reply",
            message_text(self.peer.updates(child, since=since), "agent_message_chunk"),
        )
        return child
