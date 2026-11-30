using Isoplane.Abi;
using Isoplane.Runtime;
using Xunit;

namespace Isoplane.AspNetCore.Tests;

public sealed class FutureTableTests
{
    [Fact]
    public async Task Refused_future_allocation_fails_without_registering_an_unresolvable_wait()
    {
        int before = FutureTable.Count;
        FutureTable.Open(105, 1);
        try { await Assert.ThrowsAsync<IOException>(() => FutureTable.Start(105, () => 0).Completion); }
        finally { FutureTable.Close(105); }
        Assert.Equal(before, FutureTable.Count);
    }

    [Fact]
    public async Task Operations_past_the_dispatch_cap_start_in_order_as_earlier_ones_complete()
    {
        var dispatch = GuestDispatch.Begin(new DispatchRecord { DispatchId = 7, PendingFuturesLimit = 2 });
        try
        {
            var started = new List<long>();
            var operations = new List<HostOperation>();
            for (long id = 101; id <= 105; id++)
            {
                long future = id;
                operations.Add(FutureTable.Start(dispatch.Id, () => { started.Add(future); return future; }));
            }
            Assert.Equal(new[] { 101L, 102L }, started);
            Assert.True(FutureTable.Owned(7) == 2, "the cap holds two; the three not started are queued");

            Assert.True(FutureTable.Complete(102, Ok(2)), "a completion settles its operation");
            Assert.Equal(new[] { 101L, 102L, 103L }, started);
            Assert.True(FutureTable.Complete(101, Ok(1)) && FutureTable.Complete(103, Ok(3)), "completions release their slots");
            Assert.Equal(new[] { 101L, 102L, 103L, 104L, 105L }, started);
            Assert.True(FutureTable.Complete(104, Ok(4)) && FutureTable.Complete(105, Ok(5)), "the last operations complete");

            for (int index = 0; index < operations.Count; index++)
            {
                var result = await operations[index].Completion;
                Assert.True(result.Kind == ResultKind.Ok && result.Ok[0] == index + 1, $"operation {index + 1} must receive its own result");
            }
            Assert.True(FutureTable.Owned(7) == 0, "nothing is left pending");
        }
        finally { dispatch.End(); }
    }

    [Fact]
    public async Task A_waiting_operation_cancelled_before_it_starts_never_reaches_the_host()
    {
        var dispatch = GuestDispatch.Begin(new DispatchRecord { DispatchId = 8, PendingFuturesLimit = 1 });
        try
        {
            var first = FutureTable.Start(dispatch.Id, () => 201);
            bool startedSecond = false;
            var second = FutureTable.Start(dispatch.Id, () => { startedSecond = true; return 202; });
            second.Cancel();
            var cancelled = await second.Completion;
            Assert.True(cancelled.Kind == ResultKind.Err && cancelled.Err == FutureError.Cancelled, "cancellation settles the wait");
            Assert.True(FutureTable.Complete(201, Ok(1)), "the first operation completes");
            Assert.False(startedSecond, "a cancelled operation must not start when its slot frees");
            Assert.True((await first.Completion).Kind == ResultKind.Ok, "the first operation keeps its result");
        }
        finally { dispatch.End(); }
    }

    [Fact]
    public void Work_a_dispatch_leaves_behind_keeps_its_cap_until_the_instance_is_told_its_own()
    {
        var started = new List<long>();
        var dispatch = GuestDispatch.Begin(new DispatchRecord { DispatchId = 9, PendingFuturesLimit = 1 });
        FutureTable.Start(dispatch.Id, () => { started.Add(301); return 301; });
        FutureTable.Start(dispatch.Id, () => { started.Add(302); return 302; });
        dispatch.End();
        Assert.Equal(new[] { 301L }, started);
        Assert.True(FutureTable.Owned(FutureTable.InstanceLane) == 1, "the instance inherits the pending operation");

        FutureTable.Open(FutureTable.InstanceLane, 2);
        FutureTable.Start(FutureTable.InstanceLane, () => { started.Add(303); return 303; });
        Assert.Equal(new[] { 301L, 302L }, started);
        Assert.True(FutureTable.Complete(301, Ok(1)) && FutureTable.Complete(302, Ok(2)) && FutureTable.Complete(303, Ok(3)),
            "the handed-over operations complete under the instance's cap");
        Assert.Equal(new[] { 301L, 302L, 303L }, started);
    }

    [Fact]
    public void Restoring_an_execution_context_restores_its_request_owner()
    {
        using var first = DispatchPartition.Mark(71);
        var saved = ExecutionContext.Capture()!;
        using var second = DispatchPartition.Mark(72);
        ExecutionContext.Run(saved, _ => Assert.Equal(71UL, DispatchPartition.Owner), null);
        Assert.Equal(72UL, DispatchPartition.Owner);
    }

    [Fact]
    public async Task A_closed_request_cannot_start_another_host_operation()
    {
        FutureTable.Open(106, 1);
        FutureTable.Close(106);
        var operation = FutureTable.Start(106, () => throw new InvalidOperationException("closed owner reached the host"));
        Assert.Equal(FutureError.Cancelled, (await operation.Completion).Err);
    }

    private static ResultRecord Ok(byte value) => new() { Kind = ResultKind.Ok, Ok = [value] };
}
