use super::OrderBook;
use crate::{OrderId, Quantity, QueueEntry, Side, TimeInForce, command::*, outcome::*};

use std::cmp::Reverse;

impl OrderBook {
    /// Execute an amend command against the order book and return the execution outcome
    pub(super) fn execute_amend(&mut self, meta: CommandMeta, cmd: &AmendCmd) -> CommandOutcome {
        let (was_bid_empty, was_ask_empty) = (
            self.is_side_empty(Side::Buy),
            self.is_side_empty(Side::Sell),
        );

        let result = match &cmd.patch {
            AmendPatch::Limit(patch) => self.amend_limit_order(meta, cmd.order_id, patch),
            AmendPatch::Pegged(patch) => self.amend_pegged_order(meta, cmd.order_id, patch),
            AmendPatch::PriceConditional(patch) => {
                self.amend_price_conditional_order(meta, cmd.order_id, patch)
            }
        };
        let target = match result {
            Ok(outcome) => outcome,
            Err(failure) => return CommandOutcome::Rejected(failure),
        };

        let triggered = self.process_order_cascade(meta, was_bid_empty, was_ask_empty);

        CommandOutcome::Applied(CommandReport::Amend(CommandEffects::new(target, triggered)))
    }

    /// Amend a limit order
    fn amend_limit_order(
        &mut self,
        meta: CommandMeta,
        id: OrderId,
        patch: &LimitOrderPatch,
    ) -> Result<OrderOutcome, CommandFailure> {
        if patch.is_empty() {
            return Err(CommandFailure::InvalidCommand(CommandError::EmptyPatch));
        }

        if patch.has_expired_time_in_force(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        let order = self
            .limit
            .orders
            .get_mut(&id)
            .ok_or(CommandFailure::OrderNotFound)?;

        let (old_price, old_visible_quantity, old_hidden_quantity, old_expires_at) = (
            order.price(),
            order.visible_quantity(),
            order.hidden_quantity(),
            order.time_in_force().expires_at(),
        );

        patch.apply(order).map_err(CommandFailure::InvalidCommand)?;

        // New expires at
        if let Some(TimeInForce::Gtd(expires_at)) = patch.time_in_force
            && old_expires_at.is_none_or(|old| old != expires_at)
        {
            self.limit.expiration_queue.push(Reverse((expires_at, id)));
        }

        let sequence_number = meta.sequence_number;

        // Price change: move the order to the new price level
        if let Some(price) = patch.price
            && price != old_price
        {
            order.update_time_priority(sequence_number);

            let old_level_id = order.level_id();
            let order = order.inner().clone();

            self.apply_limit_order_removal(
                sequence_number,
                old_level_id,
                old_price,
                old_visible_quantity,
                old_hidden_quantity,
                order.side(),
            );

            let mut outcome = OrderOutcome::new(id);

            if !self.has_crossable_order(order.side(), order.price()) {
                if order.is_immediate() {
                    self.limit.orders.remove(&id);

                    outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                        requested: order.total_quantity(),
                        available: Quantity(0),
                    });
                    return Ok(outcome);
                }

                let level_id = self.apply_limit_order_addition(
                    sequence_number,
                    id,
                    order.price(),
                    order.visible_quantity(),
                    order.hidden_quantity(),
                    order.side(),
                );

                self.limit
                    .orders
                    .get_mut(&id)
                    .unwrap()
                    .update_level_id(level_id);

                return Ok(outcome);
            }

            if order.post_only() {
                self.limit.orders.remove(&id);

                outcome.set_cancel_reason(CancelReason::PostOnlyWouldTake);
                return Ok(outcome);
            }

            if order.time_in_force() == TimeInForce::Fok {
                let executable_quantity = self.max_executable_quantity_with_limit_price_unchecked(
                    order.side(),
                    order.price(),
                    order.total_quantity(),
                );
                if executable_quantity < order.total_quantity() {
                    self.limit.orders.remove(&id);

                    outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                        requested: order.total_quantity(),
                        available: executable_quantity,
                    });
                    return Ok(outcome);
                }
            }

            let result = self.match_order(
                sequence_number,
                order.side(),
                Some(order.price()),
                order.total_quantity(),
            );
            let executed_quantity = result.executed_quantity();
            outcome.set_match_result(result);

            let remaining_quantity = order.total_quantity() - executed_quantity;
            if remaining_quantity.is_zero() {
                self.limit.orders.remove(&id);

                return Ok(outcome);
            }

            if order.time_in_force() == TimeInForce::Ioc {
                self.limit.orders.remove(&id);

                outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                    requested: order.total_quantity(),
                    available: executed_quantity,
                });
                return Ok(outcome);
            }

            let quantity_policy = order
                .quantity_policy()
                .with_remaining_quantity(remaining_quantity);

            let level_id = self.apply_limit_order_addition(
                sequence_number,
                id,
                order.price(),
                quantity_policy.visible_quantity(),
                quantity_policy.hidden_quantity(),
                order.side(),
            );

            let order = self.limit.orders.get_mut(&id).unwrap();
            order.update_level_id(level_id);
            order.update_quantity_policy(quantity_policy);

            return Ok(outcome);
        }

        if let Some(quantity_policy) = patch.quantity_policy
            && (quantity_policy.visible_quantity() != old_visible_quantity
                || quantity_policy.hidden_quantity() != old_hidden_quantity)
        {
            let level_id = order.level_id();
            let level = &mut self.limit.levels[level_id];
            level.visible_quantity =
                level.visible_quantity + quantity_policy.visible_quantity() - old_visible_quantity;
            level.hidden_quantity =
                level.hidden_quantity + quantity_policy.hidden_quantity() - old_hidden_quantity;

            // Lose time priority due to quantity increase
            if quantity_policy.visible_quantity() > old_visible_quantity {
                order.update_time_priority(sequence_number);
                level.push(QueueEntry::new(sequence_number, id));
            }
        }

        Ok(OrderOutcome::new(id))
    }

    /// Amend a pegged order
    fn amend_pegged_order(
        &mut self,
        meta: CommandMeta,
        id: OrderId,
        patch: &PeggedOrderPatch,
    ) -> Result<OrderOutcome, CommandFailure> {
        if patch.is_empty() {
            return Err(CommandFailure::InvalidCommand(CommandError::EmptyPatch));
        }

        if patch.has_expired_time_in_force(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        let order = self
            .pegged
            .orders
            .get_mut(&id)
            .ok_or(CommandFailure::OrderNotFound)?;

        let (old_peg_reference, old_quantity, old_expires_at) = (
            order.peg_reference(),
            order.quantity(),
            order.time_in_force().expires_at(),
        );

        patch.apply(order).map_err(CommandFailure::InvalidCommand)?;

        // New expires at
        if let Some(TimeInForce::Gtd(expires_at)) = patch.time_in_force
            && old_expires_at.is_none_or(|old| old != expires_at)
        {
            self.pegged.expiration_queue.push(Reverse((expires_at, id)));
        }

        let sequence_number = meta.sequence_number;

        // Peg reference change: move the order to the new peg level
        if let Some(peg_reference) = patch.peg_reference
            && peg_reference != old_peg_reference
        {
            order.update_time_priority(sequence_number);

            let order = order.inner().clone();

            self.pegged
                .apply_order_removal(old_peg_reference, old_quantity, order.side());

            let mut outcome = OrderOutcome::new(id);

            if peg_reference.is_always_maker() {
                self.pegged.apply_order_addition(
                    sequence_number,
                    id,
                    order.peg_reference(),
                    order.quantity(),
                    order.side(),
                );

                return Ok(outcome);
            }

            if self.is_side_empty(order.side().opposite()) {
                if order.is_immediate() {
                    self.pegged.orders.remove(&id);

                    outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                        requested: order.quantity(),
                        available: Quantity(0),
                    });
                    return Ok(outcome);
                }

                self.pegged.apply_order_addition(
                    sequence_number,
                    id,
                    order.peg_reference(),
                    order.quantity(),
                    order.side(),
                );

                return Ok(outcome);
            }

            if order.time_in_force() == TimeInForce::Fok {
                let executable_quantity =
                    self.max_executable_quantity_unchecked(order.side(), order.quantity());
                if executable_quantity < order.quantity() {
                    self.pegged.orders.remove(&id);

                    outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                        requested: order.quantity(),
                        available: executable_quantity,
                    });
                    return Ok(outcome);
                }
            }

            let result = self.match_order(sequence_number, order.side(), None, order.quantity());
            let executed_quantity = result.executed_quantity();
            outcome.set_match_result(result);

            let remaining_quantity = order.quantity() - executed_quantity;
            if remaining_quantity.is_zero() {
                self.pegged.orders.remove(&id);

                return Ok(outcome);
            }

            if order.time_in_force() == TimeInForce::Ioc {
                self.pegged.orders.remove(&id);

                outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                    requested: order.quantity(),
                    available: executed_quantity,
                });
                return Ok(outcome);
            }

            self.pegged
                .orders
                .get_mut(&id)
                .unwrap()
                .update_quantity(remaining_quantity);

            self.pegged.apply_order_addition(
                sequence_number,
                id,
                order.peg_reference(),
                remaining_quantity,
                order.side(),
            );

            return Ok(outcome);
        }

        if let Some(quantity) = patch.quantity
            && quantity != old_quantity
        {
            let level = match order.side() {
                Side::Buy => &mut self.pegged.bid_levels[order.peg_reference().as_index()],
                Side::Sell => &mut self.pegged.ask_levels[order.peg_reference().as_index()],
            };
            level.quantity = level.quantity + quantity - old_quantity;

            // Lose time priority due to quantity increase
            if quantity > old_quantity {
                order.update_time_priority(sequence_number);
                level.push(QueueEntry::new(sequence_number, id));
            }
        }

        Ok(OrderOutcome::new(id))
    }

    /// Amend a price-conditional order
    fn amend_price_conditional_order(
        &mut self,
        meta: CommandMeta,
        id: OrderId,
        patch: &PriceConditionalOrderPatch,
    ) -> Result<OrderOutcome, CommandFailure> {
        if patch.is_empty() {
            return Err(CommandFailure::InvalidCommand(CommandError::EmptyPatch));
        }

        if patch.has_expired_time_in_force(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        let order = self
            .price_conditional
            .orders
            .get_mut(&id)
            .ok_or(CommandFailure::OrderNotFound)?;

        let (old_level_id, old_condition) = (order.level_id(), order.price_condition());

        patch.apply(order).map_err(CommandFailure::InvalidCommand)?;

        let condition = order.price_condition();

        let sequence_number = meta.sequence_number;

        // Any change to the trigger condition or target order resets time priority
        order.update_time_priority(sequence_number);

        let outcome = OrderOutcome::new(id);

        let queue_entry = QueueEntry::new(sequence_number, id);

        if self.last_trade_price.is_none() {
            // All the price-conditional orders have to be checked and activated in order when the first trade occurs
            self.price_conditional.pre_trade_level.push(queue_entry);
        }

        if condition == old_condition {
            self.price_conditional.levels[old_level_id].push(queue_entry);
            return Ok(outcome);
        }

        let old_trigger_price = old_condition.trigger_price();
        if let Some(last_trade_price) = self.last_trade_price
            && condition.is_met(last_trade_price)
        {
            self.price_conditional
                .ready_orders
                .push_back((id, order.inner().clone()));

            self.price_conditional
                .apply_order_removal(old_level_id, old_trigger_price);

            return Ok(outcome);
        }

        let trigger_price = condition.trigger_price();
        if trigger_price != old_trigger_price {
            self.price_conditional
                .apply_order_removal(old_level_id, old_trigger_price);

            let level_id =
                self.price_conditional
                    .apply_order_addition(sequence_number, id, trigger_price);

            self.price_conditional
                .orders
                .get_mut(&id)
                .unwrap()
                .update_level_id(level_id);

            return Ok(outcome);
        }

        self.price_conditional.levels[old_level_id].push(queue_entry);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests_amend_limit_order {
    use super::*;
    use crate::*;

    fn amend(
        book: &mut OrderBook,
        seq: u64,
        ts: u64,
        order_id: OrderId,
        patch: LimitOrderPatch,
    ) -> CommandOutcome {
        book.execute_amend(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &AmendCmd {
                order_id,
                patch: AmendPatch::Limit(patch),
            },
        )
    }

    fn unwrap_amend_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Amend(effects)) => effects,
            other => panic!("expected applied amend, got: {other:?}"),
        }
    }

    #[test]
    fn reject_empty_patch() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let outcome = amend(&mut book, 1, 0, OrderId(0), LimitOrderPatch::new());

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::EmptyPatch)) => {}
            other => panic!("expected empty patch rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_expired_tif() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let outcome = amend(
            &mut book,
            1,
            1000,
            OrderId(0),
            LimitOrderPatch::new()
                .with_price(Price(100))
                .with_time_in_force(TimeInForce::Gtd(Timestamp(1000))),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_order_not_found() {
        let mut book = OrderBook::new("TEST");

        let outcome = amend(
            &mut book,
            1,
            0,
            OrderId(999),
            LimitOrderPatch::new().with_price(Price(100)),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::OrderNotFound) => {}
            other => panic!("expected order not found, got: {other:?}"),
        }
    }

    #[test]
    fn price_change_reprioritizes_order_and_move_to_new_price_level() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(10));
        assert_eq!(
            book.limit.get_bid_level(Price(100)).unwrap().queue(),
            &[QueueEntry::new(SequenceNumber(0), OrderId(0))]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            LimitOrderPatch::new()
                .with_price(Price(101))
                .with_quantity_policy(QuantityPolicy::Standard {
                    quantity: Quantity(10),
                }),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));
        assert!(effects.target_order().cancel_reason().is_none());

        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(1));
        assert_eq!(order.price(), Price(101));
        assert_eq!(order.total_quantity(), Quantity(10));
        assert_eq!(
            book.limit.get_bid_level(Price(101)).unwrap().queue(),
            &[QueueEntry::new(SequenceNumber(1), OrderId(0))]
        );
        assert!(!book.limit.bids.contains_key(&Price(100)));
    }

    #[test]
    fn price_change_matches_order() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_limit_order(
            SequenceNumber(1),
            OrderId(1),
            LimitOrder::new(
                Price(101),
                QuantityPolicy::Standard {
                    quantity: Quantity(15),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(1),
            LimitOrderPatch::new().with_price(Price(100)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(1));

        let match_result = effects.target_order().match_result().unwrap();
        assert_eq!(match_result.executed_quantity(), Quantity(10));
        assert_eq!(
            match_result.trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );

        assert!(!book.limit.orders.contains_key(&OrderId(0)));
        assert!(book.limit.orders.contains_key(&OrderId(1)));

        let order = book.limit.orders.get(&OrderId(1)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(2));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(5));

        assert!(!book.limit.bids.contains_key(&Price(100)));
        assert!(!book.limit.asks.contains_key(&Price(101)));
        assert_eq!(
            book.limit.get_ask_level(Price(100)).unwrap().queue(),
            &[QueueEntry::new(SequenceNumber(2), OrderId(1))]
        );
    }

    #[test]
    fn gtd_patch_updates_expiration_queue() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            LimitOrderPatch::new()
                .with_price(Price(100))
                .with_quantity_policy(QuantityPolicy::Standard {
                    quantity: Quantity(10),
                })
                .with_time_in_force(TimeInForce::Gtd(Timestamp(2000))),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));
        assert!(book.limit.orders.contains_key(&OrderId(0)));
        assert!(!book.limit.expiration_queue.is_empty());
    }

    #[test]
    fn quantity_decrease_no_reprioritization() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_limit_order(
            SequenceNumber(1),
            OrderId(1),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(20),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(10));

        let level = book.limit.get_bid_level(Price(100)).unwrap();
        assert_eq!(level.visible_quantity, Quantity(30));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(0),
            LimitOrderPatch::new().with_quantity_policy(QuantityPolicy::Standard {
                quantity: Quantity(5),
            }),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(5));

        let level = book.limit.get_bid_level(Price(100)).unwrap();
        assert_eq!(level.visible_quantity, Quantity(25));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );
    }

    #[test]
    fn quantity_increase_reprioritizes_order() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_limit_order(
            SequenceNumber(1),
            OrderId(1),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(20),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(10));

        let level = book.limit.get_bid_level(Price(100)).unwrap();
        assert_eq!(level.visible_quantity, Quantity(30));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(0),
            LimitOrderPatch::new().with_quantity_policy(QuantityPolicy::Standard {
                quantity: Quantity(20),
            }),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.limit.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(2));
        assert_eq!(order.price(), Price(100));
        assert_eq!(order.total_quantity(), Quantity(20));

        let level = book.limit.get_bid_level(Price(100)).unwrap();
        assert_eq!(level.visible_quantity, Quantity(40));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1)),
                QueueEntry::new(SequenceNumber(2), OrderId(0))
            ]
        );
    }

    fn limit_order(side: Side, price: u64, quantity: u64, tif: TimeInForce) -> LimitOrder {
        LimitOrder::new(
            Price(price),
            QuantityPolicy::Standard {
                quantity: Quantity(quantity),
            },
            OrderFlags::new(side, false, tif),
        )
    }

    /// Seed one resting GTC order of 10 units per price, with IDs starting from 0
    fn seed_levels(book: &mut OrderBook, side: Side, prices: &[u64]) {
        for (i, price) in prices.iter().enumerate() {
            book.add_limit_order(
                SequenceNumber(i as u64),
                OrderId(i as u64),
                limit_order(side, *price, 10, TimeInForce::Gtc),
            );
        }
    }

    #[test]
    fn price_change_does_not_match_buy_order_above_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Sell, &[100, 101, 105]);
        book.add_limit_order(
            SequenceNumber(3),
            OrderId(3),
            limit_order(Side::Buy, 90, 25, TimeInForce::Gtc),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            4,
            0,
            OrderId(3),
            LimitOrderPatch::new().with_price(Price(101)),
        ));

        // Every level up to the new limit price is matched, but nothing beyond it.
        let amended = effects.target_order();
        assert_eq!(
            amended.match_result().unwrap().trades(),
            &[
                Trade::new(OrderId(0), Price(100), Quantity(10)),
                Trade::new(OrderId(1), Price(101), Quantity(10)),
            ]
        );
        assert!(amended.cancel_reason().is_none());

        // The remaining quantity rests at the new limit price.
        let resting = book.limit.orders.get(&OrderId(3)).unwrap();
        assert_eq!(resting.price(), Price(101));
        assert_eq!(resting.total_quantity(), Quantity(5));
        assert_eq!(book.best_bid_price(), Some(Price(101)));

        // The level beyond the limit price is untouched.
        assert_eq!(book.best_ask_price(), Some(Price(105)));
        let untouched = book.limit.orders.get(&OrderId(2)).unwrap();
        assert_eq!(untouched.total_quantity(), Quantity(10));
    }

    #[test]
    fn price_change_does_not_match_sell_order_below_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Buy, &[100, 99, 95]);
        book.add_limit_order(
            SequenceNumber(3),
            OrderId(3),
            limit_order(Side::Sell, 110, 25, TimeInForce::Gtc),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            4,
            0,
            OrderId(3),
            LimitOrderPatch::new().with_price(Price(99)),
        ));

        // Every level down to the new limit price is matched, but nothing beyond it.
        let amended = effects.target_order();
        assert_eq!(
            amended.match_result().unwrap().trades(),
            &[
                Trade::new(OrderId(0), Price(100), Quantity(10)),
                Trade::new(OrderId(1), Price(99), Quantity(10)),
            ]
        );
        assert!(amended.cancel_reason().is_none());

        // The remaining quantity rests at the new limit price.
        let resting = book.limit.orders.get(&OrderId(3)).unwrap();
        assert_eq!(resting.price(), Price(99));
        assert_eq!(resting.total_quantity(), Quantity(5));
        assert_eq!(book.best_ask_price(), Some(Price(99)));

        // The level beyond the limit price is untouched.
        assert_eq!(book.best_bid_price(), Some(Price(95)));
        let untouched = book.limit.orders.get(&OrderId(2)).unwrap();
        assert_eq!(untouched.total_quantity(), Quantity(10));
    }

    #[test]
    fn price_change_to_ioc_cancels_remaining_at_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Sell, &[100, 105]);
        book.add_limit_order(
            SequenceNumber(2),
            OrderId(2),
            limit_order(Side::Buy, 90, 15, TimeInForce::Gtc),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            3,
            0,
            OrderId(2),
            LimitOrderPatch::new()
                .with_price(Price(100))
                .with_time_in_force(TimeInForce::Ioc),
        ));

        let amended = effects.target_order();
        assert_eq!(
            amended.match_result().unwrap().trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );
        assert_eq!(
            amended.cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(15),
                available: Quantity(10)
            })
        );
        assert!(!book.limit.orders.contains_key(&OrderId(2)));
        assert_eq!(book.best_bid_price(), None);
        assert_eq!(book.best_ask_price(), Some(Price(105)));
    }
}

#[cfg(test)]
mod tests_amend_pegged_order {
    use super::*;
    use crate::*;

    fn amend(
        book: &mut OrderBook,
        seq: u64,
        ts: u64,
        order_id: OrderId,
        patch: PeggedOrderPatch,
    ) -> CommandOutcome {
        book.execute_amend(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &AmendCmd {
                order_id,
                patch: AmendPatch::Pegged(patch),
            },
        )
    }

    fn unwrap_amend_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Amend(effects)) => effects,
            other => panic!("expected applied amend, got: {other:?}"),
        }
    }

    #[test]
    fn reject_empty_patch() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let outcome = amend(&mut book, 1, 0, OrderId(0), PeggedOrderPatch::new());

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::EmptyPatch)) => {}
            other => panic!("expected empty patch rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_expired_tif() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let outcome = amend(
            &mut book,
            1,
            1000,
            OrderId(0),
            PeggedOrderPatch::new()
                .with_quantity(Quantity(10))
                .with_time_in_force(TimeInForce::Gtd(Timestamp(1000))),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_order_not_found() {
        let mut book = OrderBook::new("TEST");

        let outcome = amend(
            &mut book,
            1,
            0,
            OrderId(999),
            PeggedOrderPatch::new().with_quantity(Quantity(5)),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::OrderNotFound) => {}
            other => panic!("expected order not found, got: {other:?}"),
        }
    }

    #[test]
    fn peg_reference_change_reprioritizes_order_and_move_to_new_peg_level() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.peg_reference(), PegReference::Primary);
        assert_eq!(order.quantity(), Quantity(10));
        assert_eq!(
            book.pegged.bid_levels[PegReference::Primary.as_index()].queue(),
            &[QueueEntry::new(SequenceNumber(0), OrderId(0))]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PeggedOrderPatch::new()
                .with_peg_reference(PegReference::Market)
                .with_quantity(Quantity(10)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(1));
        assert_eq!(order.peg_reference(), PegReference::Market);
        assert_eq!(order.quantity(), Quantity(10));
        assert_eq!(
            book.pegged.bid_levels[PegReference::Market.as_index()].queue(),
            &[QueueEntry::new(SequenceNumber(1), OrderId(0))]
        );
    }

    #[test]
    fn peg_reference_change_to_market_matches_order() {
        let mut book = OrderBook::new("TEST");
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_pegged_order(
            SequenceNumber(1),
            OrderId(1),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(15),
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(1),
            PeggedOrderPatch::new().with_peg_reference(PegReference::Market),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(1));

        let match_result = effects.target_order().match_result().unwrap();
        assert_eq!(match_result.executed_quantity(), Quantity(10));
        assert_eq!(
            match_result.trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );

        assert!(!book.limit.orders.contains_key(&OrderId(0)));
        assert!(book.pegged.orders.contains_key(&OrderId(1)));

        let order = book.pegged.orders.get(&OrderId(1)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(2));
        assert_eq!(order.peg_reference(), PegReference::Market);
        assert_eq!(order.quantity(), Quantity(5));
        assert_eq!(
            book.pegged.ask_levels[PegReference::Market.as_index()].queue(),
            &[QueueEntry::new(SequenceNumber(2), OrderId(1))]
        );
    }

    #[test]
    fn gtd_patch_updates_expiration_queue() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PeggedOrderPatch::new()
                .with_quantity(Quantity(10))
                .with_time_in_force(TimeInForce::Gtd(Timestamp(2000))),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));
        assert!(book.pegged.orders.contains_key(&OrderId(0)));
        assert!(!book.pegged.expiration_queue.is_empty());
    }

    #[test]
    fn quantity_decrease_no_reprioritization() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_pegged_order(
            SequenceNumber(1),
            OrderId(1),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(20),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.peg_reference(), PegReference::Primary);
        assert_eq!(order.quantity(), Quantity(10));

        let level = &mut book.pegged.bid_levels[PegReference::Primary.as_index()];
        assert_eq!(level.quantity, Quantity(30));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(0),
            PeggedOrderPatch::new().with_quantity(Quantity(5)),
        ));

        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.peg_reference(), PegReference::Primary);
        assert_eq!(order.quantity(), Quantity(5));

        let level = &mut book.pegged.bid_levels[PegReference::Primary.as_index()];
        assert_eq!(level.quantity, Quantity(25));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );
    }

    #[test]
    fn quantity_increase_reprioritizes_order() {
        let mut book = OrderBook::new("TEST");
        book.add_pegged_order(
            SequenceNumber(0),
            OrderId(0),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        book.add_pegged_order(
            SequenceNumber(1),
            OrderId(1),
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(20),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(0));
        assert_eq!(order.peg_reference(), PegReference::Primary);
        assert_eq!(order.quantity(), Quantity(10));

        let level = &mut book.pegged.bid_levels[PegReference::Primary.as_index()];
        assert_eq!(level.quantity, Quantity(30));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1))
            ]
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(0),
            PeggedOrderPatch::new().with_quantity(Quantity(20)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.pegged.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(2));
        assert_eq!(order.peg_reference(), PegReference::Primary);
        assert_eq!(order.quantity(), Quantity(20));

        let level = &mut book.pegged.bid_levels[PegReference::Primary.as_index()];
        assert_eq!(level.quantity, Quantity(40));
        assert_eq!(
            level.queue(),
            &[
                QueueEntry::new(SequenceNumber(0), OrderId(0)),
                QueueEntry::new(SequenceNumber(1), OrderId(1)),
                QueueEntry::new(SequenceNumber(2), OrderId(0))
            ]
        );
    }

    /// Seed a resting buy limit order of 10 units at 100 with ID 0
    fn seed_bid(book: &mut OrderBook) {
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        );
    }

    /// Seed a resting primary pegged sell order with ID 1
    fn seed_primary_pegged_ask(book: &mut OrderBook, quantity: Quantity) {
        book.add_pegged_order(
            SequenceNumber(1),
            OrderId(1),
            PeggedOrder::new(
                PegReference::Primary,
                quantity,
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );
    }

    /// Assert that the pegged order with ID 1 left nothing behind in the book
    fn assert_pegged_ask_removed(book: &mut OrderBook) {
        assert!(!book.pegged.orders.contains_key(&OrderId(1)));
        for level in &book.pegged.ask_levels {
            assert_eq!(level.quantity(), Quantity(0));
            assert_eq!(level.order_count(), 0);
        }

        // Any later command on the order must be rejected.
        let outcome = book.execute_cancel(
            SequenceNumber(3),
            &CancelCmd {
                order_id: OrderId(1),
                order_kind: OrderKind::Pegged,
            },
        );
        match outcome {
            CommandOutcome::Rejected(CommandFailure::OrderNotFound) => {}
            other => panic!("expected order not found, got: {other:?}"),
        }
    }

    #[test]
    fn peg_reference_change_to_market_removes_filled_order() {
        let mut book = OrderBook::new("TEST");
        seed_bid(&mut book);
        seed_primary_pegged_ask(&mut book, Quantity(10));

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(1),
            PeggedOrderPatch::new().with_peg_reference(PegReference::Market),
        ));

        let amended = effects.target_order();
        assert_eq!(
            amended.match_result().unwrap().trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );
        assert!(amended.cancel_reason().is_none());
        assert_pegged_ask_removed(&mut book);
    }

    #[test]
    fn peg_reference_change_to_market_removes_ioc_order_after_partial_match() {
        let mut book = OrderBook::new("TEST");
        seed_bid(&mut book);
        seed_primary_pegged_ask(&mut book, Quantity(15));

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(1),
            PeggedOrderPatch::new()
                .with_peg_reference(PegReference::Market)
                .with_time_in_force(TimeInForce::Ioc),
        ));

        let amended = effects.target_order();
        assert_eq!(
            amended.match_result().unwrap().trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );
        assert_eq!(
            amended.cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(15),
                available: Quantity(10)
            })
        );
        assert_pegged_ask_removed(&mut book);
    }

    #[test]
    fn peg_reference_change_to_market_removes_fok_order_on_insufficient_liquidity() {
        let mut book = OrderBook::new("TEST");
        seed_bid(&mut book);
        seed_primary_pegged_ask(&mut book, Quantity(15));

        let effects = unwrap_amend_effects(amend(
            &mut book,
            2,
            0,
            OrderId(1),
            PeggedOrderPatch::new()
                .with_peg_reference(PegReference::Market)
                .with_time_in_force(TimeInForce::Fok),
        ));

        let amended = effects.target_order();
        assert!(amended.match_result().is_none());
        assert_eq!(
            amended.cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(15),
                available: Quantity(10)
            })
        );
        // The FOK order must not consume any liquidity.
        assert_eq!(book.best_bid_price(), Some(Price(100)));
        assert_pegged_ask_removed(&mut book);
    }

    #[test]
    fn peg_reference_change_to_market_removes_immediate_order_on_empty_opposite_side() {
        for time_in_force in [TimeInForce::Ioc, TimeInForce::Fok] {
            let mut book = OrderBook::new("TEST");
            seed_primary_pegged_ask(&mut book, Quantity(10));

            let effects = unwrap_amend_effects(amend(
                &mut book,
                2,
                0,
                OrderId(1),
                PeggedOrderPatch::new()
                    .with_peg_reference(PegReference::Market)
                    .with_time_in_force(time_in_force),
            ));

            let amended = effects.target_order();
            assert!(amended.match_result().is_none());
            assert_eq!(
                amended.cancel_reason(),
                Some(&CancelReason::InsufficientLiquidity {
                    requested: Quantity(10),
                    available: Quantity(0)
                })
            );
            assert_pegged_ask_removed(&mut book);
        }
    }
}

#[cfg(test)]
mod tests_amend_price_conditional_order {
    use super::*;
    use crate::*;

    fn amend(
        book: &mut OrderBook,
        seq: u64,
        ts: u64,
        order_id: OrderId,
        patch: PriceConditionalOrderPatch,
    ) -> CommandOutcome {
        book.execute_amend(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &AmendCmd {
                order_id,
                patch: AmendPatch::PriceConditional(patch),
            },
        )
    }

    fn unwrap_amend_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Amend(effects)) => effects,
            other => panic!("expected applied amend, got: {other:?}"),
        }
    }

    fn make_pco(trigger_price: Price, direction: TriggerDirection) -> PriceConditionalOrder {
        PriceConditionalOrder::new(
            PriceCondition::new(trigger_price, direction),
            TriggerOrder::Market(MarketOrder::new(Quantity(10), Side::Buy, false)),
        )
    }

    #[test]
    fn reject_empty_patch() {
        let mut book = OrderBook::new("TEST");
        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(100), TriggerDirection::AtOrAbove),
        );

        let outcome = amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PriceConditionalOrderPatch::new(),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::EmptyPatch)) => {}
            other => panic!("expected empty patch rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_expired_target_order_time_in_force() {
        let mut book = OrderBook::new("TEST");
        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(100), TriggerDirection::AtOrAbove),
        );

        let expired_target = TriggerOrder::Limit(LimitOrder::new(
            Price(100),
            QuantityPolicy::Standard {
                quantity: Quantity(10),
            },
            OrderFlags::new(Side::Buy, false, TimeInForce::Gtd(Timestamp(1000))),
        ));

        let outcome = amend(
            &mut book,
            1,
            1000,
            OrderId(0),
            PriceConditionalOrderPatch::new().with_target_order(expired_target),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn reject_order_not_found() {
        let mut book = OrderBook::new("TEST");

        let outcome = amend(
            &mut book,
            1,
            0,
            OrderId(999),
            PriceConditionalOrderPatch::new()
                .with_price_condition(PriceCondition::new(Price(100), TriggerDirection::AtOrAbove)),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::OrderNotFound) => {}
            other => panic!("expected order not found, got: {other:?}"),
        }
    }

    #[test]
    fn condition_unchanged_requeues_same_level_and_enqueues_pre_trade_when_no_last_trade() {
        let mut book = OrderBook::new("TEST");
        assert!(book.last_trade_price.is_none());

        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(100), TriggerDirection::AtOrAbove),
        );

        let old_level_id = book
            .price_conditional
            .orders
            .get(&OrderId(0))
            .unwrap()
            .level_id();

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PriceConditionalOrderPatch::new().with_target_order(TriggerOrder::Market(
                MarketOrder::new(Quantity(20), Side::Buy, false),
            )),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.price_conditional.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(1));
        assert_eq!(order.level_id(), old_level_id);

        assert_eq!(
            book.price_conditional
                .pre_trade_level
                .queue()
                .back()
                .copied(),
            Some(QueueEntry::new(SequenceNumber(1), OrderId(0)))
        );
        assert_eq!(
            book.price_conditional.levels[old_level_id]
                .queue()
                .back()
                .copied(),
            Some(QueueEntry::new(SequenceNumber(1), OrderId(0)))
        );
    }

    #[test]
    fn condition_changed_and_is_met_moves_order_to_ready_queue_when_last_trade_exists() {
        let mut book = OrderBook::new("TEST");
        book.last_trade_price = Some(Price(105));

        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(200), TriggerDirection::AtOrAbove),
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PriceConditionalOrderPatch::new()
                .with_price_condition(PriceCondition::new(Price(100), TriggerDirection::AtOrAbove)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        // Ready orders are consumed immediately by cascade processing.
        assert!(book.price_conditional.pre_trade_level.queue().is_empty());
        assert!(book.price_conditional.ready_orders.is_empty());
        assert_eq!(effects.triggered_orders().len(), 1);
        assert_eq!(effects.triggered_orders()[0].order_id(), OrderId(0));
    }

    #[test]
    fn trigger_price_change_moves_order_to_new_trigger_level_and_updates_level_id() {
        let mut book = OrderBook::new("TEST");
        book.last_trade_price = Some(Price(50)); // present, but won't meet either condition

        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(100), TriggerDirection::AtOrAbove),
        );

        let _old_level_id = book
            .price_conditional
            .orders
            .get(&OrderId(0))
            .unwrap()
            .level_id();
        assert!(
            book.price_conditional
                .trigger_prices
                .contains_key(&Price(100))
        );

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PriceConditionalOrderPatch::new()
                .with_price_condition(PriceCondition::new(Price(120), TriggerDirection::AtOrAbove)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        let order = book.price_conditional.orders.get(&OrderId(0)).unwrap();
        assert_eq!(order.time_priority(), SequenceNumber(1));
        assert_eq!(order.trigger_price(), Price(120));

        // Old trigger price mapping is removed (single-order setup). Note that slab indices may be
        // reused immediately, so do not assert that `old_level_id` is vacant.
        assert!(
            !book
                .price_conditional
                .trigger_prices
                .contains_key(&Price(100))
        );

        // New level exists and order points to it
        let new_level_id = *book
            .price_conditional
            .trigger_prices
            .get(&Price(120))
            .unwrap();
        assert_eq!(order.level_id(), new_level_id);
        assert_eq!(
            book.price_conditional.levels[new_level_id].queue(),
            &[QueueEntry::new(SequenceNumber(1), OrderId(0))]
        );
    }

    #[test]
    fn condition_changed_but_same_trigger_price_requeues_old_level() {
        let mut book = OrderBook::new("TEST");

        book.add_price_conditional_order(
            SequenceNumber(0),
            OrderId(0),
            make_pco(Price(100), TriggerDirection::AtOrAbove),
        );

        let old_level_id = book
            .price_conditional
            .orders
            .get(&OrderId(0))
            .unwrap()
            .level_id();

        let effects = unwrap_amend_effects(amend(
            &mut book,
            1,
            0,
            OrderId(0),
            PriceConditionalOrderPatch::new()
                .with_price_condition(PriceCondition::new(Price(100), TriggerDirection::AtOrBelow)),
        ));
        assert_eq!(effects.target_order().order_id(), OrderId(0));

        assert!(book.price_conditional.ready_orders.is_empty());
        assert_eq!(
            book.price_conditional.levels[old_level_id]
                .queue()
                .back()
                .copied(),
            Some(QueueEntry::new(SequenceNumber(1), OrderId(0)))
        );
    }
}
