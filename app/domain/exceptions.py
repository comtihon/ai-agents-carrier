from __future__ import annotations


class NotFoundError(Exception):
    """Raised when a requested resource does not exist."""


class RunOwnershipLostError(Exception):
    """This process no longer owns the run it was executing.

    Another replica took the run over after this one's lease ran out, or the
    run was terminated. The run must stop executing here; its new owner (or
    nobody, for a terminated run) carries on.
    """

    def __init__(self, run_id: str, detail: str = "") -> None:
        super().__init__(
            f"run {run_id}: ownership lost{': ' + detail if detail else ''}; "
            "this replica stops executing it"
        )
        self.run_id = run_id


class StaleRunWriteError(RunOwnershipLostError):
    """A run write was refused because the run changed hands since it was loaded.

    Every write of a run is fenced on the ``epoch`` the writer loaded; the
    epoch goes up whenever the run changes owner. Reload the run before
    writing again, or stop if this process was executing it.
    """

    def __init__(self, run_id: str, expected_epoch: int, current_epoch: int | None) -> None:
        RunOwnershipLostError.__init__(
            self, run_id,
            f"write refused, loaded at epoch {expected_epoch} but the run is at epoch {current_epoch}",
        )
        self.expected_epoch = expected_epoch
        self.current_epoch = current_epoch


class RunBusyError(Exception):
    """The run cannot be executed here: another replica (or task) is executing
    it, it finished, or the copy the caller holds is out of date."""

    def __init__(self, run_id: str, detail: str) -> None:
        super().__init__(f"run {run_id}: not executed here, {detail}")
        self.run_id = run_id
        self.detail = detail
