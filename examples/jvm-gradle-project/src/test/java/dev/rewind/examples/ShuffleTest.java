package dev.rewind.examples;

import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Random;

import static org.junit.jupiter.api.Assertions.assertEquals;

public class ShuffleTest {

    @Test
    @Tag("buggy")
    public void shuffleBuggy() {
        List<Integer> items = new ArrayList<>(List.of(1, 2, 3, 4, 5));
        Collections.shuffle(items);
        int bonus = new Random().nextInt(2);
        assertEquals(1, items.get(0) + bonus, "assumed shuffled first element and random bonus");
    }

    @Test
    public void shuffleFixed() {
        List<Integer> items = new ArrayList<>(List.of(1, 2, 3, 4, 5));
        Collections.shuffle(items);
        items.sort(Integer::compareTo);
        assertEquals(List.of(1, 2, 3, 4, 5), items);
    }
}
