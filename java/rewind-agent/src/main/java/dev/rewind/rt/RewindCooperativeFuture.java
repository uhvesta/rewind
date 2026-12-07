package dev.rewind.rt;

/**
 * Marker interface for cooperative Future implementations that await
 * completion via RewindScheduler rather than native LockSupport.park().
 */
public interface RewindCooperativeFuture {
}
