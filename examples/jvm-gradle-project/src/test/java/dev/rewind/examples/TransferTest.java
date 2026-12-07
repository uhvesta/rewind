package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import java.util.concurrent.locks.ReentrantLock;

import static org.junit.jupiter.api.Assertions.assertEquals;

public class TransferTest {
    private static final class Account {
        final int id;
        final ReentrantLock lock = new ReentrantLock();
        int balance;

        Account(int id, int balance) {
            this.id = id;
            this.balance = balance;
        }
    }

    @Test
    @Tag("buggy")
    public void transferBuggy() throws InterruptedException {
        Account a = new Account(1, 100);
        Account b = new Account(2, 100);

        Thread t1 = new Thread(() -> transferUnsorted(a, b, 10));
        Thread t2 = new Thread(() -> transferUnsorted(b, a, 20));
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        assertEquals(200, a.balance + b.balance);
    }

    @Test
    public void transferFixed() throws InterruptedException {
        Account a = new Account(1, 100);
        Account b = new Account(2, 100);

        Thread t1 = new Thread(() -> transferOrdered(a, b, 10));
        Thread t2 = new Thread(() -> transferOrdered(b, a, 20));
        t1.start();
        t2.start();
        t1.join();
        t2.join();
        assertEquals(200, a.balance + b.balance);
        assertEquals(110, a.balance);
        assertEquals(90, b.balance);
    }

    private static void transferUnsorted(Account from, Account to, int amount) {
        from.lock.lock();
        try {
            to.lock.lock();
            try {
                from.balance -= amount;
                to.balance += amount;
            } finally {
                to.lock.unlock();
            }
        } finally {
            from.lock.unlock();
        }
    }

    private static void transferOrdered(Account from, Account to, int amount) {
        Account first = from.id < to.id ? from : to;
        Account second = from.id < to.id ? to : from;
        first.lock.lock();
        try {
            second.lock.lock();
            try {
                from.balance -= amount;
                to.balance += amount;
            } finally {
                second.lock.unlock();
            }
        } finally {
            first.lock.unlock();
        }
    }
}
