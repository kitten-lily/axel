use crate::*;

pub(crate) fn key(value: &str) -> Result<(), Error> {
    require(!value.trim().is_empty(), "empty key")?;
    require(value.len() <= KEY_BYTES_MAX, "key too long")
}

fn text(value: &str) -> Result<(), Error> {
    require(!value.trim().is_empty(), "empty text")?;
    require(value.len() <= TEXT_BYTES_MAX, "text too long")
}

impl RunSpec {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        key(&self.run_id)?;
        key(&self.root_thread)?;
        key(&self.controller_environment)?;
        let limits = &self.limits;
        require((1..=TASKS_MAX).contains(&limits.tasks_max), "task limit")?;
        require((1..=STARTS_MAX).contains(&limits.starts_max), "start limit")?;
        require(
            (1..=COMMANDS_MAX).contains(&limits.commands_max),
            "command limit",
        )?;
        require(
            (1..=limits.starts_max).contains(&limits.active_max),
            "active limit",
        )?;
        require(
            (1..=limits.starts_max).contains(&limits.depth_max),
            "depth limit",
        )?;
        require(limits.spend_microusd_max > 0, "spend limit")?;
        require(limits.lease_ms > 0, "lease duration")?;
        require(limits.deadline_ms > 0, "deadline")
    }
}

impl Run {
    pub(crate) fn new(spec: RunSpec) -> Result<Self, Error> {
        spec.validate()?;
        Ok(Self {
            spec,
            phase: RunPhase::Active,
            at_ms: 0,
            tasks: Default::default(),
            attempts: Default::default(),
            ordinary_commands: 0,
        })
    }

    /// Unknown workers retain capacity; expiry alone cannot prove a process stopped.
    pub fn active(&self) -> u32 {
        let count = self
            .attempts
            .values()
            .filter(|attempt| {
                !matches!(
                    attempt.phase,
                    AttemptPhase::Exited { .. } | AttemptPhase::Running { waiting: true, .. }
                )
            })
            .count();
        assert!(count <= STARTS_MAX as usize);
        u32::try_from(count).expect("attempts are bounded by STARTS_MAX")
    }

    pub fn committed_microusd(&self) -> u64 {
        self.attempts.values().fold(0_u64, |sum, attempt| {
            let amount = match attempt.phase {
                AttemptPhase::Exited { usage_microusd } => usage_microusd,
                _ => attempt.reservation_microusd,
            };
            sum.saturating_add(amount)
        })
    }

    pub(crate) fn apply(&mut self, request: &Request) -> Result<Receipt, Error> {
        request.validate()?;
        require(request.at_ms >= self.at_ms, "clock moved backwards")?;
        let terminal = matches!(
            request.command,
            Command::Cancel
                | Command::Observe {
                    observation: Observation::Exited { .. },
                    ..
                }
        );
        if !terminal {
            require(
                self.ordinary_commands < self.spec.limits.commands_max,
                "command budget exhausted",
            )?;
        }
        let receipt = self.apply_command(&request.command, request.at_ms)?;
        if !terminal {
            self.ordinary_commands = self
                .ordinary_commands
                .checked_add(1)
                .expect("bounded command count");
        }
        self.at_ms = request.at_ms;
        if self.phase == RunPhase::Cancelling
            && self
                .attempts
                .values()
                .all(|a| matches!(a.phase, AttemptPhase::Exited { .. }))
        {
            self.phase = RunPhase::Cancelled;
        }
        assert!(self.tasks.len() <= self.spec.limits.tasks_max as usize);
        assert!(self.attempts.len() <= self.spec.limits.starts_max as usize);
        Ok(receipt)
    }

    fn apply_command(&mut self, command: &Command, at_ms: u64) -> Result<Receipt, Error> {
        match command {
            Command::Post {
                brief,
                dependencies,
            } => return self.post(brief, dependencies, at_ms),
            Command::Admit {
                task,
                parent,
                reservation_microusd,
            } => return self.admit(*task, *parent, *reservation_microusd, at_ms),
            Command::BeginLaunch { attempt } => {
                self.admitting(at_ms)?;
                let attempt = self.live_attempt(*attempt, at_ms)?;
                require(
                    attempt.phase == AttemptPhase::Reserved,
                    "launch already begun",
                )?;
                attempt.phase = AttemptPhase::Launching;
            }
            Command::Observe {
                attempt,
                observation,
            } => self.observe(*attempt, observation)?,
            Command::Renew { attempt } => {
                self.accepting_work(at_ms)?;
                let until = self.lease_until(at_ms);
                self.live_attempt(*attempt, at_ms)?.lease_until_ms = until;
            }
            Command::SetWaiting { attempt, waiting } => {
                self.set_waiting(*attempt, *waiting, at_ms)?
            }
            Command::Submit { attempt, evidence } => self.submit(*attempt, evidence, at_ms)?,
            Command::Accept { attempt } => self.accept(*attempt, at_ms)?,
            Command::Pause => {
                require(self.phase == RunPhase::Active, "run is not active")?;
                self.phase = RunPhase::Paused;
            }
            Command::Resume => {
                require(self.phase == RunPhase::Paused, "run is not paused")?;
                require(at_ms < self.spec.limits.deadline_ms, "deadline reached")?;
                self.phase = RunPhase::Active;
            }
            Command::Cancel => self.cancel()?,
        }
        Ok(Receipt::Acknowledged)
    }

    fn admitting(&self, at_ms: u64) -> Result<(), Error> {
        require(self.phase == RunPhase::Active, "run is not active")?;
        require(at_ms < self.spec.limits.deadline_ms, "deadline reached")
    }

    fn accepting_work(&self, at_ms: u64) -> Result<(), Error> {
        require(
            matches!(self.phase, RunPhase::Active | RunPhase::Paused),
            "run is stopping",
        )?;
        require(at_ms < self.spec.limits.deadline_ms, "deadline reached")
    }

    fn lease_until(&self, at_ms: u64) -> u64 {
        at_ms
            .saturating_add(self.spec.limits.lease_ms)
            .min(self.spec.limits.deadline_ms)
    }

    fn post(&mut self, brief: &str, dependencies: &[TaskId], at_ms: u64) -> Result<Receipt, Error> {
        self.admitting(at_ms)?;
        text(brief)?;
        require(
            self.tasks.len() < self.spec.limits.tasks_max as usize,
            "task capacity exhausted",
        )?;
        require(
            dependencies.len() <= self.tasks.len(),
            "too many dependencies",
        )?;
        let mut seen = std::collections::BTreeSet::new();
        for dependency in dependencies {
            require(self.tasks.contains_key(dependency), "unknown dependency")?;
            require(seen.insert(*dependency), "duplicate dependency")?;
        }
        let id = TaskId(u32::try_from(self.tasks.len()).expect("bounded tasks") + 1);
        let prior = self.tasks.insert(
            id,
            Task {
                brief: brief.into(),
                dependencies: dependencies.into(),
                current_attempt: None,
                is_accepted: false,
            },
        );
        assert!(prior.is_none(), "task identities are never reused");
        Ok(Receipt::Task(id))
    }

    fn admit(
        &mut self,
        task: TaskId,
        parent: Option<AttemptId>,
        reservation: u64,
        at_ms: u64,
    ) -> Result<Receipt, Error> {
        self.admitting(at_ms)?;
        self.task_claimable(task, at_ms)?;
        require(
            self.attempts.len() < self.spec.limits.starts_max as usize,
            "start budget exhausted",
        )?;
        require(
            self.active() < self.spec.limits.active_max,
            "active capacity exhausted",
        )?;
        require(reservation > 0, "empty spend reservation")?;
        let committed = self
            .committed_microusd()
            .checked_add(reservation)
            .ok_or_else(|| Error::Invalid("spend overflow".into()))?;
        require(
            committed <= self.spec.limits.spend_microusd_max,
            "spend budget exhausted",
        )?;
        let depth = match parent {
            Some(id) => {
                let ancestor = self.current_attempt(id, at_ms)?;
                require(
                    matches!(ancestor.phase, AttemptPhase::Running { .. }),
                    "parent is not running",
                )?;
                ancestor.depth.checked_add(1).expect("bounded parent depth")
            }
            None => 1,
        };
        require(depth <= self.spec.limits.depth_max, "depth limit reached")?;
        let id = AttemptId(u32::try_from(self.attempts.len()).expect("bounded attempts") + 1);
        let prior = self.attempts.insert(
            id,
            Attempt {
                task,
                parent,
                depth,
                lease_until_ms: self.lease_until(at_ms),
                reservation_microusd: reservation,
                evidence: None,
                session_id: None,
                phase: AttemptPhase::Reserved,
            },
        );
        assert!(prior.is_none(), "attempt generations are never reused");
        self.tasks
            .get_mut(&task)
            .expect("task validated")
            .current_attempt = Some(id);
        Ok(Receipt::Attempt(id))
    }

    fn task_claimable(&self, task: TaskId, at_ms: u64) -> Result<(), Error> {
        let work = self
            .tasks
            .get(&task)
            .ok_or_else(|| Error::Invalid("unknown task".into()))?;
        require(!work.is_accepted, "task already accepted")?;
        for dependency in &work.dependencies {
            require(
                self.tasks[dependency].is_accepted,
                "dependency not accepted",
            )?;
        }
        if let Some(id) = work.current_attempt {
            let previous = &self.attempts[&id];
            require(
                matches!(previous.phase, AttemptPhase::Exited { .. })
                    || at_ms >= previous.lease_until_ms,
                "task already claimed",
            )?;
        }
        Ok(())
    }

    fn current_attempt(&self, id: AttemptId, at_ms: u64) -> Result<&Attempt, Error> {
        let attempt = self
            .attempts
            .get(&id)
            .ok_or_else(|| Error::Invalid("unknown attempt".into()))?;
        require(
            self.tasks[&attempt.task].current_attempt == Some(id),
            "stale attempt",
        )?;
        require(at_ms < attempt.lease_until_ms, "lease expired")?;
        Ok(attempt)
    }

    fn live_attempt(&mut self, id: AttemptId, at_ms: u64) -> Result<&mut Attempt, Error> {
        let attempt = self.current_attempt(id, at_ms)?;
        require(
            !matches!(attempt.phase, AttemptPhase::Exited { .. }),
            "attempt exited",
        )?;
        Ok(self.attempts.get_mut(&id).expect("attempt validated"))
    }

    fn set_waiting(&mut self, id: AttemptId, waiting: bool, at_ms: u64) -> Result<(), Error> {
        self.accepting_work(at_ms)?;
        let attempt = self.current_attempt(id, at_ms)?;
        let AttemptPhase::Running {
            waiting: was_waiting,
            ..
        } = attempt.phase
        else {
            return Err(Error::Invalid("attempt is not running".into()));
        };
        require(waiting != was_waiting, "waiting state unchanged")?;
        if !waiting {
            require(
                self.active() < self.spec.limits.active_max,
                "active capacity exhausted",
            )?;
        }
        let attempt = self.attempts.get_mut(&id).expect("attempt validated");
        let AttemptPhase::Running { waiting: value, .. } = &mut attempt.phase else {
            unreachable!("running phase validated");
        };
        *value = waiting;
        Ok(())
    }

    fn submit(&mut self, id: AttemptId, evidence: &str, at_ms: u64) -> Result<(), Error> {
        self.accepting_work(at_ms)?;
        text(evidence)?;
        let attempt = self.live_attempt(id, at_ms)?;
        require(
            matches!(attempt.phase, AttemptPhase::Running { .. }),
            "attempt is not running",
        )?;
        require(attempt.evidence.is_none(), "evidence already submitted")?;
        attempt.evidence = Some(evidence.into());
        Ok(())
    }

    fn accept(&mut self, id: AttemptId, at_ms: u64) -> Result<(), Error> {
        self.accepting_work(at_ms)?;
        let attempt = self.current_attempt(id, at_ms)?;
        require(
            matches!(attempt.phase, AttemptPhase::Exited { .. }),
            "exit not confirmed",
        )?;
        require(attempt.evidence.is_some(), "no evidence submitted")?;
        let task = attempt.task;
        require(!self.tasks[&task].is_accepted, "task already accepted")?;
        self.tasks
            .get_mut(&task)
            .expect("task validated")
            .is_accepted = true;
        Ok(())
    }

    fn observe(&mut self, id: AttemptId, observation: &Observation) -> Result<(), Error> {
        let attempt = self
            .attempts
            .get(&id)
            .ok_or_else(|| Error::Invalid("unknown attempt".into()))?;
        require(
            !matches!(attempt.phase, AttemptPhase::Exited { .. }),
            "exit already recorded",
        )?;
        require(
            attempt.phase != AttemptPhase::Reserved,
            "launch has not begun",
        )?;
        let next = match observation {
            Observation::Live { session_id } => {
                key(session_id)?;
                if let Some(prior) = &attempt.session_id {
                    require(prior == session_id, "session identity changed")?;
                }
                require(
                    !matches!(attempt.phase, AttemptPhase::Running { .. }),
                    "session already observed",
                )?;
                // Session IDs stay attached after uncertainty and exit.
                require(
                    !self.attempts.iter().any(|(other_id, other)| {
                        *other_id != id && other.session_id.as_ref() == Some(session_id)
                    }),
                    "session already attached",
                )?;
                AttemptPhase::Running { waiting: false }
            }
            Observation::Unknown => {
                require(
                    attempt.phase != AttemptPhase::Unknown,
                    "outcome already unknown",
                )?;
                AttemptPhase::Unknown
            }
            Observation::Exited { usage_microusd } => AttemptPhase::Exited {
                usage_microusd: *usage_microusd,
            },
        };
        let attempt = self.attempts.get_mut(&id).expect("attempt validated");
        if let Observation::Live { session_id } = observation {
            attempt.session_id = Some(session_id.clone());
        }
        attempt.phase = next;
        Ok(())
    }

    fn cancel(&mut self) -> Result<(), Error> {
        require(
            matches!(self.phase, RunPhase::Active | RunPhase::Paused),
            "cancellation already requested",
        )?;
        self.phase = RunPhase::Cancelling;
        for attempt in self.attempts.values_mut() {
            if attempt.phase == AttemptPhase::Reserved {
                attempt.phase = AttemptPhase::Exited { usage_microusd: 0 };
            }
        }
        Ok(())
    }
}
