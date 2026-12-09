// 5-port GALS dual-VC wormhole router.
//   p = 0..4 : North, East, South, West, Local; every port runs on its own
//   port_clk[p] / port_rst_n[p]. Each legal (input i, output j != i, VC v)
//   path owns a dedicated crosspoint dual-clock FIFO of VC_CREDITS entries.

module gals_async_vc_router_5p #(
    parameter integer FLIT_W     = 32,
    parameter integer GRID_X     = 4,
    parameter integer GRID_Y     = 4,
    parameter integer LOCAL_X    = 1,
    parameter integer LOCAL_Y    = 1,
    parameter integer VC_CREDITS = 4
) (
    input  logic [4:0]            port_clk,
    input  logic [4:0]            port_rst_n,

    input  logic [4:0]            in_valid,
    input  logic [4:0]            in_vc,
    input  logic [5*2-1:0]        in_type,
    input  logic [5*FLIT_W-1:0]   in_flit,
    output logic [5*2-1:0]        in_credit_toggle,

    output logic [4:0]            out_valid,
    output logic [4:0]            out_vc,
    output logic [5*2-1:0]        out_type,
    output logic [5*FLIT_W-1:0]   out_flit,
    input  logic [5*2-1:0]        out_credit_toggle
);
    localparam integer DW = FLIT_W + 2;
    localparam integer PW = $clog2(VC_CREDITS) + 1;

    // Writer-side buses are indexed (i, j, v) -> i*10 + j*2 + v.
    // Reader-side buses are indexed (j, i, v) -> j*10 + i*2 + v.
    logic [49:0]      xp_wen;
    logic [5*DW-1:0]  xp_wdata;
    logic [50*PW-1:0] xp_occ;
    logic [49:0]      xp_ren;
    logic [49:0]      xp_rempty;
    logic [50*DW-1:0] xp_rdata;

    logic [9:0]       ctog_q;
    logic [4:0]       ovalid_q;

    genvar p, i, j, v;
    generate
        for (p = 0; p < 5; p = p + 1) begin : gen_port
            rtr_in_port #(
                .PORT_ID    (p),
                .FLIT_W     (FLIT_W),
                .GRID_X     (GRID_X),
                .GRID_Y     (GRID_Y),
                .LOCAL_X    (LOCAL_X),
                .LOCAL_Y    (LOCAL_Y),
                .VC_CREDITS (VC_CREDITS)
            ) u_in (
                .clk           (port_clk[p]),
                .rst_n         (port_rst_n[p]),
                .in_valid      (in_valid[p]),
                .in_vc         (in_vc[p]),
                .in_type       (in_type[p*2 +: 2]),
                .in_flit       (in_flit[p*FLIT_W +: FLIT_W]),
                .credit_toggle (ctog_q[p*2 +: 2]),
                .xp_wen        (xp_wen[p*10 +: 10]),
                .xp_wdata      (xp_wdata[p*DW +: DW]),
                .xp_occ        (xp_occ[p*10*PW +: 10*PW])
            );

            rtr_out_port #(
                .FLIT_W     (FLIT_W),
                .VC_CREDITS (VC_CREDITS)
            ) u_out (
                .clk               (port_clk[p]),
                .rst_n             (port_rst_n[p]),
                .out_valid         (ovalid_q[p]),
                .out_vc            (out_vc[p]),
                .out_type          (out_type[p*2 +: 2]),
                .out_flit          (out_flit[p*FLIT_W +: FLIT_W]),
                .out_credit_toggle (out_credit_toggle[p*2 +: 2]),
                .xp_rempty         (xp_rempty[p*10 +: 10]),
                .xp_rdata          (xp_rdata[p*10*DW +: 10*DW]),
                .xp_ren            (xp_ren[p*10 +: 10])
            );

            // Reset assertion forces the handshake outputs low immediately,
            // including before the first local clock edge.
            assign out_valid[p]            = ovalid_q[p] & port_rst_n[p];
            assign in_credit_toggle[p*2+:2] = ctog_q[p*2 +: 2] & {2{port_rst_n[p]}};
        end

        for (i = 0; i < 5; i = i + 1) begin : gen_xi
            for (j = 0; j < 5; j = j + 1) begin : gen_xj
                for (v = 0; v < 2; v = v + 1) begin : gen_xv
                    localparam integer WI = i*10 + j*2 + v;
                    localparam integer RI = j*10 + i*2 + v;
                    if (i != j) begin : g_fifo
                        rtr_xp_fifo #(
                            .WIDTH (DW),
                            .DEPTH (VC_CREDITS)
                        ) u_fifo (
                            .wclk   (port_clk[i]),
                            .wrst_n (port_rst_n[i]),
                            .wen    (xp_wen[WI]),
                            .wdata  (xp_wdata[i*DW +: DW]),
                            .wocc   (xp_occ[WI*PW +: PW]),
                            .rclk   (port_clk[j]),
                            .rrst_n (port_rst_n[j]),
                            .ren    (xp_ren[RI]),
                            .rempty (xp_rempty[RI]),
                            .rdata  (xp_rdata[RI*DW +: DW])
                        );
                    end else begin : g_none
                        assign xp_occ[WI*PW +: PW]   = '0;
                        assign xp_rempty[RI]         = 1'b1;
                        assign xp_rdata[RI*DW +: DW] = '0;
                    end
                end
            end
        end
    endgenerate

endmodule
