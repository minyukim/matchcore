use super::OrderBook;
use crate::{QueueEntry, command::*, orders::*, outcome::*, types::*};

impl OrderBook {
    /// Execute a submit command against the order book and return the execution outcome
    pub(super) fn execute_submit(&mut self, meta: CommandMeta, cmd: &SubmitCmd) -> CommandOutcome {
        let (was_bid_empty, was_ask_empty) = (
            self.is_side_empty(Side::Buy),
            self.is_side_empty(Side::Sell),
        );

        let result = match &cmd.order {
            NewOrder::Market(order) => self.submit_market_order(meta.sequence_number, order),
            NewOrder::Limit(order) => self.submit_limit_order(meta, order),
            NewOrder::Pegged(order) => self.submit_pegged_order(meta, order),
            NewOrder::PriceConditional(order) => self.submit_price_conditional_order(meta, order),
        };
        let target = match result {
            Ok(outcome) => outcome,
            Err(failure) => return CommandOutcome::Rejected(failure),
        };

        let triggered = self.process_order_cascade(meta, was_bid_empty, was_ask_empty);

        CommandOutcome::Applied(CommandReport::Submit(CommandEffects::new(
            target, triggered,
        )))
    }

    /// Submit a market order
    fn submit_market_order(
        &mut self,
        sequence_number: SequenceNumber,
        order: &MarketOrder,
    ) -> Result<OrderOutcome, CommandFailure> {
        order.validate().map_err(CommandFailure::InvalidCommand)?;

        Ok(self.submit_validated_market_order(
            sequence_number,
            OrderId::from(sequence_number),
            order,
        ))
    }

    /// Submit a validated market order
    pub(super) fn submit_validated_market_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &MarketOrder,
    ) -> OrderOutcome {
        let mut outcome = OrderOutcome::new(id);

        if self.is_side_empty(order.side().opposite()) {
            outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                requested: order.quantity(),
                available: Quantity(0),
            });
            return outcome;
        }

        let result = self.match_order(sequence_number, order.side(), None, order.quantity());
        let executed_quantity = result.executed_quantity();
        outcome.set_match_result(result);

        let remaining_quantity = order.quantity() - executed_quantity;
        if remaining_quantity.is_zero() {
            return outcome;
        }

        // If the order is a market to limit order and there is a remaining quantity,
        // convert it to a limit order at the last trade price
        if order.market_to_limit() {
            // The last trade price is guaranteed to exist because the order was matched
            let price = self.last_trade_price.unwrap();

            self.add_limit_order(
                sequence_number,
                id,
                LimitOrder::new(
                    price,
                    QuantityPolicy::Standard {
                        quantity: remaining_quantity,
                    },
                    OrderFlags::new(order.side(), false, TimeInForce::Gtc),
                ),
            );

            return outcome;
        }

        outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
            requested: order.quantity(),
            available: executed_quantity,
        });

        outcome
    }

    /// Submit a limit order
    fn submit_limit_order(
        &mut self,
        meta: CommandMeta,
        order: &LimitOrder,
    ) -> Result<OrderOutcome, CommandFailure> {
        order.validate().map_err(CommandFailure::InvalidCommand)?;

        if order.is_expired(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        Ok(self.submit_validated_limit_order(
            meta.sequence_number,
            OrderId::from(meta.sequence_number),
            order,
        ))
    }

    /// Submit a validated limit order
    pub(super) fn submit_validated_limit_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &LimitOrder,
    ) -> OrderOutcome {
        if self.has_crossable_order(order.side(), order.price()) {
            self.submit_crossable_order(sequence_number, id, order)
        } else {
            self.submit_non_crossable_order(sequence_number, id, order)
        }
    }

    /// Submit a crossable order
    fn submit_crossable_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &LimitOrder,
    ) -> OrderOutcome {
        let mut outcome = OrderOutcome::new(id);

        if order.post_only() {
            outcome.set_cancel_reason(CancelReason::PostOnlyWouldTake);
            return outcome;
        }

        if order.time_in_force() == TimeInForce::Fok {
            let executable_quantity = self.max_executable_quantity_with_limit_price_unchecked(
                order.side(),
                order.price(),
                order.total_quantity(),
            );
            if executable_quantity < order.total_quantity() {
                outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                    requested: order.total_quantity(),
                    available: executable_quantity,
                });
                return outcome;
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
            return outcome;
        }

        if order.time_in_force() == TimeInForce::Ioc {
            outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                requested: order.total_quantity(),
                available: executed_quantity,
            });
            return outcome;
        }

        let quantity_policy = order
            .quantity_policy()
            .with_remaining_quantity(remaining_quantity);

        self.add_limit_order(
            sequence_number,
            id,
            LimitOrder::new(order.price(), quantity_policy, order.flags().clone()),
        );

        outcome
    }

    /// Submit a non-crossable order
    fn submit_non_crossable_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &LimitOrder,
    ) -> OrderOutcome {
        let mut outcome = OrderOutcome::new(id);

        if order.is_immediate() {
            outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                requested: order.total_quantity(),
                available: Quantity(0),
            });
            return outcome;
        }

        self.add_limit_order(sequence_number, id, order.clone());

        outcome
    }

    /// Submit a pegged order
    fn submit_pegged_order(
        &mut self,
        meta: CommandMeta,
        order: &PeggedOrder,
    ) -> Result<OrderOutcome, CommandFailure> {
        order.validate().map_err(CommandFailure::InvalidCommand)?;

        if order.is_expired(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        Ok(self.submit_validated_pegged_order(
            meta.sequence_number,
            OrderId::from(meta.sequence_number),
            order,
        ))
    }

    /// Submit a validated pegged order
    pub(super) fn submit_validated_pegged_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PeggedOrder,
    ) -> OrderOutcome {
        match order.peg_reference() {
            PegReference::Primary => self.submit_primary_pegged_order(sequence_number, id, order),
            PegReference::Market => self.submit_market_pegged_order(sequence_number, id, order),
            PegReference::MidPrice => {
                self.submit_mid_price_pegged_order(sequence_number, id, order)
            }
        }
    }

    /// Submit a primary pegged order
    fn submit_primary_pegged_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PeggedOrder,
    ) -> OrderOutcome {
        self.submit_unmarketable_pegged_order(sequence_number, id, order)
    }

    /// Submit a market pegged order
    fn submit_market_pegged_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PeggedOrder,
    ) -> OrderOutcome {
        let mut outcome = OrderOutcome::new(id);

        if self.is_side_empty(order.side().opposite()) {
            if order.is_immediate() {
                outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                    requested: order.quantity(),
                    available: Quantity(0),
                });
                return outcome;
            }

            self.add_pegged_order(sequence_number, id, order.clone());

            return outcome;
        }

        if order.time_in_force() == TimeInForce::Fok {
            let executable_quantity =
                self.max_executable_quantity_unchecked(order.side(), order.quantity());
            if executable_quantity < order.quantity() {
                outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                    requested: order.quantity(),
                    available: executable_quantity,
                });
                return outcome;
            }
        }

        let result = self.match_order(sequence_number, order.side(), None, order.quantity());
        let executed_quantity = result.executed_quantity();
        outcome.set_match_result(result);

        let remaining_quantity = order.quantity() - executed_quantity;
        if remaining_quantity.is_zero() {
            return outcome;
        }

        if order.time_in_force() == TimeInForce::Ioc {
            outcome.set_cancel_reason(CancelReason::InsufficientLiquidity {
                requested: order.quantity(),
                available: executed_quantity,
            });
            return outcome;
        }

        self.add_pegged_order(
            sequence_number,
            id,
            PeggedOrder::new(
                order.peg_reference(),
                remaining_quantity,
                order.flags().clone(),
            ),
        );

        outcome
    }

    /// Submit a mid price pegged order
    fn submit_mid_price_pegged_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PeggedOrder,
    ) -> OrderOutcome {
        self.submit_unmarketable_pegged_order(sequence_number, id, order)
    }

    /// Submit an unmarketable pegged order
    fn submit_unmarketable_pegged_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PeggedOrder,
    ) -> OrderOutcome {
        self.add_pegged_order(sequence_number, id, order.clone());

        OrderOutcome::new(id)
    }

    /// Submit a price-conditional order
    fn submit_price_conditional_order(
        &mut self,
        meta: CommandMeta,
        order: &PriceConditionalOrder,
    ) -> Result<OrderOutcome, CommandFailure> {
        order.validate().map_err(CommandFailure::InvalidCommand)?;

        if order.is_expired(meta.timestamp) {
            return Err(CommandFailure::InvalidCommand(CommandError::Expired));
        }

        Ok(self.submit_validated_price_conditional_order(
            meta.sequence_number,
            OrderId::from(meta.sequence_number),
            order,
        ))
    }

    /// Submit a validated price-conditional order
    pub(super) fn submit_validated_price_conditional_order(
        &mut self,
        sequence_number: SequenceNumber,
        id: OrderId,
        order: &PriceConditionalOrder,
    ) -> OrderOutcome {
        let outcome = OrderOutcome::new(id);

        match self.last_trade_price {
            None => {
                // All the price-conditional orders have to be checked and activated in order when the first trade occurs
                self.price_conditional
                    .pre_trade_level
                    .add_order_entry(QueueEntry::new(sequence_number, id));
            }
            Some(last_trade_price) => {
                if order.is_ready(last_trade_price) {
                    self.price_conditional
                        .ready_orders
                        .push_back((id, order.clone()));
                    return outcome;
                }
            }
        }

        self.add_price_conditional_order(sequence_number, id, order.clone());

        outcome
    }
}

#[cfg(test)]
mod tests_submit_market_order {
    use super::*;

    fn submit(book: &mut OrderBook, seq: u64, ts: u64, order: MarketOrder) -> CommandOutcome {
        book.execute_submit(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &SubmitCmd {
                order: NewOrder::Market(order),
            },
        )
    }

    fn unwrap_submit_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Submit(effects)) => effects,
            other => panic!("expected applied submit, got: {other:?}"),
        }
    }

    #[test]
    fn cancel_order_on_empty_opposite_side() {
        let mut book = OrderBook::new("TEST");

        let effects = unwrap_submit_effects(submit(
            &mut book,
            0,
            0,
            MarketOrder::new(Quantity(10), Side::Buy, false),
        ));

        assert_eq!(
            effects.target_order().cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(10),
                available: Quantity(0)
            })
        );
        assert!(effects.target_order().match_result().is_none());
    }

    #[test]
    fn market_to_limit_converts_remaining_to_limit_at_last_trade() {
        let mut book = OrderBook::new("TEST");

        // Seed sell-side liquidity at 100 for 5 units.
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            1,
            MarketOrder::new(Quantity(10), Side::Buy, true),
        ));

        let submitted = effects.target_order();
        assert_eq!(submitted.order_id(), OrderId(1));
        assert_eq!(
            submitted.match_result().unwrap().executed_quantity(),
            Quantity(5)
        );
        assert!(submitted.cancel_reason().is_none());
        assert_eq!(book.last_trade_price(), Some(Price(100)));

        // Remaining quantity should become a resting buy limit at last trade price.
        assert!(book.limit.orders.contains_key(&submitted.order_id()));
        let resting = book.limit.orders.get(&submitted.order_id()).unwrap();
        assert_eq!(resting.side(), Side::Buy);
        assert_eq!(resting.price(), Price(100));
        assert_eq!(resting.total_quantity(), Quantity(5));
    }
}

#[cfg(test)]
mod tests_submit_limit_order {
    use super::*;

    fn submit(book: &mut OrderBook, seq: u64, ts: u64, order: LimitOrder) -> CommandOutcome {
        book.execute_submit(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &SubmitCmd {
                order: NewOrder::Limit(order),
            },
        )
    }

    fn unwrap_submit_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Submit(effects)) => effects,
            other => panic!("expected applied submit, got: {other:?}"),
        }
    }

    #[test]
    fn reject_expired_order() {
        let mut book = OrderBook::new("TEST");

        let outcome = submit(
            &mut book,
            0,
            1000,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtd(Timestamp(1000))),
            ),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn cancel_immediate_order_on_non_crossable() {
        let mut book = OrderBook::new("TEST");

        let effects = unwrap_submit_effects(submit(
            &mut book,
            0,
            0,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Ioc),
            ),
        ));

        assert_eq!(
            effects.target_order().cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(10),
                available: Quantity(0)
            })
        );
        assert!(effects.target_order().match_result().is_none());
        assert!(book.limit.orders.is_empty());
    }

    #[test]
    fn cancel_post_only_order_on_crossable() {
        let mut book = OrderBook::new("TEST");

        // Seed sell-side best ask at 100.
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            0,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, true, TimeInForce::Gtc),
            ),
        ));

        assert_eq!(
            effects.target_order().cancel_reason(),
            Some(&CancelReason::PostOnlyWouldTake)
        );
        assert!(effects.target_order().match_result().is_none());
    }

    #[test]
    fn cancel_fok_order_on_crossable_insufficient_liquidity() {
        let mut book = OrderBook::new("TEST");

        // Seed sell-side liquidity at 100 for 5.
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            0,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Fok),
            ),
        ));

        assert_eq!(
            effects.target_order().cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(10),
                available: Quantity(5)
            })
        );
        assert!(effects.target_order().match_result().is_none());
        assert_eq!(book.last_trade_price(), None);
    }

    #[test]
    fn cancel_ioc_order_on_crossable_after_partial_match() {
        let mut book = OrderBook::new("TEST");

        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            0,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Ioc),
            ),
        ));

        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().executed_quantity(),
            Quantity(5)
        );
        assert_eq!(
            submitted.cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(10),
                available: Quantity(5)
            })
        );
        assert!(!book.limit.orders.contains_key(&submitted.order_id()));
    }

    #[test]
    fn rest_remaining_order_on_crossable_after_partial_match() {
        let mut book = OrderBook::new("TEST");

        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            0,
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(10),
                },
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        ));

        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().executed_quantity(),
            Quantity(5)
        );
        assert!(submitted.cancel_reason().is_none());
        assert_eq!(book.last_trade_price(), Some(Price(100)));

        let resting = book.limit.orders.get(&submitted.order_id()).unwrap();
        assert_eq!(resting.side(), Side::Buy);
        assert_eq!(resting.price(), Price(100));
        assert_eq!(resting.total_quantity(), Quantity(5));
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
    fn buy_order_does_not_match_above_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Sell, &[100, 101, 105]);

        let effects = unwrap_submit_effects(submit(
            &mut book,
            3,
            0,
            limit_order(Side::Buy, 101, 25, TimeInForce::Gtc),
        ));

        // Every level up to the limit price is matched, but nothing beyond it.
        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().trades(),
            &[
                Trade::new(OrderId(0), Price(100), Quantity(10)),
                Trade::new(OrderId(1), Price(101), Quantity(10)),
            ]
        );
        assert!(submitted.cancel_reason().is_none());

        // The remaining quantity rests at the limit price.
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
    fn sell_order_does_not_match_below_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Buy, &[100, 99, 95]);

        let effects = unwrap_submit_effects(submit(
            &mut book,
            3,
            0,
            limit_order(Side::Sell, 99, 25, TimeInForce::Gtc),
        ));

        // Every level down to the limit price is matched, but nothing beyond it.
        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().trades(),
            &[
                Trade::new(OrderId(0), Price(100), Quantity(10)),
                Trade::new(OrderId(1), Price(99), Quantity(10)),
            ]
        );
        assert!(submitted.cancel_reason().is_none());

        // The remaining quantity rests at the limit price.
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
    fn ioc_order_cancels_remaining_at_limit_price() {
        let mut book = OrderBook::new("TEST");
        seed_levels(&mut book, Side::Sell, &[100, 105]);

        let effects = unwrap_submit_effects(submit(
            &mut book,
            2,
            0,
            limit_order(Side::Buy, 100, 15, TimeInForce::Ioc),
        ));

        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().trades(),
            &[Trade::new(OrderId(0), Price(100), Quantity(10))]
        );
        assert_eq!(
            submitted.cancel_reason(),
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
mod tests_submit_pegged_order {
    use super::*;

    fn submit(book: &mut OrderBook, seq: u64, ts: u64, order: PeggedOrder) -> CommandOutcome {
        book.execute_submit(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &SubmitCmd {
                order: NewOrder::Pegged(order),
            },
        )
    }

    fn unwrap_submit_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Submit(effects)) => effects,
            other => panic!("expected applied submit, got: {other:?}"),
        }
    }

    #[test]
    fn reject_expired_order() {
        let mut book = OrderBook::new("TEST");

        let outcome = submit(
            &mut book,
            0,
            1000,
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtd(Timestamp(1000))),
            ),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn add_primary_pegged_order_to_book() {
        let mut book = OrderBook::new("TEST");

        let effects = unwrap_submit_effects(submit(
            &mut book,
            0,
            0,
            PeggedOrder::new(
                PegReference::Primary,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        ));

        let id = effects.target_order().order_id();
        assert!(book.pegged.orders.contains_key(&id));
        assert!(effects.target_order().match_result().is_none());
        assert!(effects.target_order().cancel_reason().is_none());
    }

    #[test]
    fn cancel_immediate_order_on_empty_opposite_side() {
        let mut book = OrderBook::new("TEST");

        let effects = unwrap_submit_effects(submit(
            &mut book,
            0,
            0,
            PeggedOrder::new(
                PegReference::Market,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Ioc),
            ),
        ));

        assert_eq!(
            effects.target_order().cancel_reason(),
            Some(&CancelReason::InsufficientLiquidity {
                requested: Quantity(10),
                available: Quantity(0)
            })
        );
        assert!(book.pegged.orders.is_empty());
    }

    #[test]
    fn rest_remaining_market_pegged_order_after_partial_match() {
        let mut book = OrderBook::new("TEST");

        // Provide sell-side liquidity so the market-pegged buy can match.
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                Price(100),
                QuantityPolicy::Standard {
                    quantity: Quantity(5),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let effects = unwrap_submit_effects(submit(
            &mut book,
            1,
            0,
            PeggedOrder::new(
                PegReference::Market,
                Quantity(10),
                OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
            ),
        ));

        let submitted = effects.target_order();
        assert_eq!(
            submitted.match_result().unwrap().executed_quantity(),
            Quantity(5)
        );
        assert!(submitted.cancel_reason().is_none());

        let resting = book.pegged.orders.get(&submitted.order_id()).unwrap();
        assert_eq!(resting.peg_reference(), PegReference::Market);
        assert_eq!(resting.side(), Side::Buy);
        assert_eq!(resting.quantity(), Quantity(5));
    }
}

#[cfg(test)]
mod tests_submit_price_conditional_order {
    use super::*;

    fn submit(
        book: &mut OrderBook,
        seq: u64,
        ts: u64,
        order: PriceConditionalOrder,
    ) -> CommandOutcome {
        book.execute_submit(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &SubmitCmd {
                order: NewOrder::PriceConditional(order),
            },
        )
    }

    fn submit_market(
        book: &mut OrderBook,
        seq: u64,
        ts: u64,
        order: MarketOrder,
    ) -> CommandOutcome {
        book.execute_submit(
            CommandMeta {
                sequence_number: SequenceNumber(seq),
                timestamp: Timestamp(ts),
            },
            &SubmitCmd {
                order: NewOrder::Market(order),
            },
        )
    }

    fn unwrap_submit_effects(outcome: CommandOutcome) -> CommandEffects {
        match outcome {
            CommandOutcome::Applied(CommandReport::Submit(effects)) => effects,
            other => panic!("expected applied submit, got: {other:?}"),
        }
    }

    fn seed_last_trade_price(book: &mut OrderBook, trade_price: Price) {
        // Create a single trade at `trade_price` so the book has a last-trade price.
        book.add_limit_order(
            SequenceNumber(0),
            OrderId(0),
            LimitOrder::new(
                trade_price,
                QuantityPolicy::Standard {
                    quantity: Quantity(1),
                },
                OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
            ),
        );

        let _ = submit_market(book, 1, 0, MarketOrder::new(Quantity(1), Side::Buy, false));
        assert_eq!(book.last_trade_price(), Some(trade_price));
    }

    #[test]
    fn reject_expired_order() {
        let mut book = OrderBook::new("TEST");

        let outcome = submit(
            &mut book,
            0,
            1000,
            PriceConditionalOrder::new(
                PriceCondition::new(Price(100), TriggerDirection::AtOrAbove),
                TriggerOrder::Limit(LimitOrder::new(
                    Price(99),
                    QuantityPolicy::Standard {
                        quantity: Quantity(10),
                    },
                    OrderFlags::new(Side::Buy, false, TimeInForce::Gtd(Timestamp(1000))),
                )),
            ),
        );

        match outcome {
            CommandOutcome::Rejected(CommandFailure::InvalidCommand(CommandError::Expired)) => {}
            other => panic!("expected expired rejection, got: {other:?}"),
        }
    }

    #[test]
    fn activate_immediately_at_or_above_submits_target_limit_order() {
        let mut book = OrderBook::new("TEST");
        seed_last_trade_price(&mut book, Price(100));

        let effects = unwrap_submit_effects(submit(
            &mut book,
            2,
            0,
            PriceConditionalOrder::new(
                PriceCondition::new(Price(100), TriggerDirection::AtOrAbove),
                TriggerOrder::Limit(LimitOrder::new(
                    Price(99),
                    QuantityPolicy::Standard {
                        quantity: Quantity(10),
                    },
                    OrderFlags::new(Side::Buy, false, TimeInForce::Gtc),
                )),
            ),
        ));

        let target = effects.target_order();
        assert_eq!(target.order_id(), OrderId(2));
        assert!(target.match_result().is_none());
        assert!(target.cancel_reason().is_none());

        let triggered = effects.triggered_orders();
        assert_eq!(triggered.len(), 1);
        assert_eq!(triggered[0].order_id(), OrderId(2));
        assert!(triggered[0].match_result().is_none());
        assert!(triggered[0].cancel_reason().is_none());

        // Target limit order should have been submitted as a normal order with the same id.
        assert!(book.limit.orders.contains_key(&OrderId(2)));
        assert!(!book.price_conditional.orders.contains_key(&OrderId(2)));
    }

    #[test]
    fn activate_immediately_at_or_below_submits_target_limit_order() {
        let mut book = OrderBook::new("TEST");
        seed_last_trade_price(&mut book, Price(100));

        let effects = unwrap_submit_effects(submit(
            &mut book,
            2,
            0,
            PriceConditionalOrder::new(
                PriceCondition::new(Price(100), TriggerDirection::AtOrBelow),
                TriggerOrder::Limit(LimitOrder::new(
                    Price(101),
                    QuantityPolicy::Standard {
                        quantity: Quantity(10),
                    },
                    OrderFlags::new(Side::Sell, false, TimeInForce::Gtc),
                )),
            ),
        ));

        let target = effects.target_order();
        assert_eq!(target.order_id(), OrderId(2));
        assert!(target.match_result().is_none());
        assert!(target.cancel_reason().is_none());

        let triggered = effects.triggered_orders();
        assert_eq!(triggered.len(), 1);
        assert_eq!(triggered[0].order_id(), OrderId(2));
        assert!(triggered[0].match_result().is_none());
        assert!(triggered[0].cancel_reason().is_none());

        assert!(book.limit.orders.contains_key(&OrderId(2)));
        assert!(!book.price_conditional.orders.contains_key(&OrderId(2)));
    }

    #[test]
    fn rest_in_price_conditional_book_when_not_triggered() {
        let mut book = OrderBook::new("TEST");
        seed_last_trade_price(&mut book, Price(100));

        let effects = unwrap_submit_effects(submit(
            &mut book,
            2,
            0,
            PriceConditionalOrder::new(
                PriceCondition::new(Price(101), TriggerDirection::AtOrAbove),
                TriggerOrder::Market(MarketOrder::new(Quantity(10), Side::Buy, false)),
            ),
        ));

        let target = effects.target_order();
        assert_eq!(target.order_id(), OrderId(2));
        assert!(target.match_result().is_none());
        assert!(target.cancel_reason().is_none());

        let triggered = effects.triggered_orders();
        assert!(triggered.is_empty());

        assert!(book.price_conditional.orders.contains_key(&OrderId(2)));
        assert!(!book.limit.orders.contains_key(&OrderId(2)));
    }
}
