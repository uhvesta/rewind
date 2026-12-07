package dev.rewind.examples;

public class TimeoutExample {
    private boolean done;

    public void timeoutBuggy() throws InterruptedException {
        done = false;
        Thread worker = new Thread(() -> {
            try {
                Thread.sleep(90);
                done = true;
            } catch (InterruptedException ignored) {
            }
        });
        worker.start();
        Thread.sleep(100);
        if (!done) {
            throw new AssertionError("Worker did not finish within 100ms sleep");
        }
    }

    public void timeoutFixed() throws InterruptedException {
        done = false;
        Thread worker = new Thread(() -> {
            try {
                Thread.sleep(90);
                done = true;
            } catch (InterruptedException ignored) {
            }
        });
        worker.start();
        worker.join();
        if (!done) {
            throw new AssertionError("Worker did not finish after join");
        }
    }

    public static void main(String[] args) throws InterruptedException {
        new TimeoutExample().timeoutFixed();
    }
}
