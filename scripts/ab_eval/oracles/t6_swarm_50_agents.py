"""T6 coordinates 50 independently checked handlers and Python gateway routes."""

from .t5_swarm_8_agents import swarm_fixture

BUNDLE = swarm_fixture(50, 10, True)
