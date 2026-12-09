(* blackbox *)
module my_sync2 (
    input  logic src_clk,
    input  logic dst_clk,
    input  logic rst_n,
    input  logic d_i,
    output logic q_o
);
endmodule

module v_prim_user_sync_cell (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    end

    logic synced;
    my_sync2 u_sync (
        .src_clk(clk_a),
        .dst_clk(clk_b),
        .rst_n  (rst_n),
        .d_i    (src_q),
        .q_o    (synced)
    );

    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) q_out <= 1'b0;
        else        q_out <= synced;
    end
endmodule
