"""Relationship annotations: quoted unions, qualified Optional, dict-style collections."""
import typing

import sqlalchemy as sa
from sqlalchemy.orm import DeclarativeBase, Mapped, attribute_keyed_dict, mapped_column, relationship


class Base(DeclarativeBase):
    pass


class Team(Base):
    __tablename__ = "teams"

    id: Mapped[int] = mapped_column(primary_key=True)
    owner_id: Mapped[int | None] = mapped_column(sa.ForeignKey("users.id"))
    owner: Mapped["User | None"] = relationship(back_populates="owned_teams", foreign_keys=[owner_id])
    lead_id: Mapped[int | None] = mapped_column(sa.ForeignKey("users.id"))
    lead: Mapped[typing.Optional["User"]] = relationship("User", foreign_keys=[lead_id])
    extensions: Mapped[typing.Mapping[str, "Extension"]] = relationship(
        back_populates="team",
        collection_class=attribute_keyed_dict("name"),
    )
    plugins: Mapped[dict[str, "Plugin"]] = relationship(
        back_populates="team",
        collection_class=attribute_keyed_dict("name"),
    )


class User(Base):
    __tablename__ = "users"

    id: Mapped[int] = mapped_column(primary_key=True)
    owned_teams: Mapped[list["Team"]] = relationship(
        back_populates="owner", foreign_keys="[Team.owner_id]"
    )


class Extension(Base):
    __tablename__ = "extensions"

    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column(sa.String(64))
    team_id: Mapped[int] = mapped_column(sa.ForeignKey("teams.id"))
    team: Mapped["Team"] = relationship(back_populates="extensions")


class Plugin(Base):
    __tablename__ = "plugins"

    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column(sa.String(64))
    team_id: Mapped[int] = mapped_column(sa.ForeignKey("teams.id"))
    team: Mapped["Team"] = relationship(back_populates="plugins")
